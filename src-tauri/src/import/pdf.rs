//! PDF text layer: the port of `from_pdf`, `_order_blocks`, `_norm_line` and the
//! running-header / page-number / hyphen heuristics.
//!
//! PyMuPDF is replaced by `lopdf`: the content stream is walked with a text-matrix
//! state machine, glyph runs are decoded through the font's own encoding (ToUnicode
//! CMap / WinAnsi), lines are grouped by baseline and lines into blocks by font size
//! and leading. The block rectangles then feed exactly the Python heuristics:
//! repetition across pages removes running headers, `_PAGE_NUM` removes page
//! numbers, `clean()` rejoins hyphenated line breaks and mid-sentence page breaks
//! are merged back together.
//!
//! Not ported: OCR (scanned PDFs) and the page-1 raster cover. Both are reported as
//! clear errors/omissions instead of guessing.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use lopdf::content::Operation;
use lopdf::Encoding;
use lopdf::{Dictionary, Document as PdfDoc, Object, ObjectId};
use regex::Regex;

use super::model::{Block, Chapter, Doc, DocKind, ImportError, ImportResult};
use super::text::clean;

// ---------------------------------------------------------------- geometry

#[derive(Debug, Clone, Copy)]
struct Mat([f32; 6]);

impl Mat {
    const IDENTITY: Mat = Mat([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    fn mul(self, other: Mat) -> Mat {
        // self × other: apply `other` first, then `self`
        let a = self.0;
        let b = other.0;
        Mat([
            a[0] * b[0] + a[2] * b[1],
            a[1] * b[0] + a[3] * b[1],
            a[0] * b[2] + a[2] * b[3],
            a[1] * b[2] + a[3] * b[3],
            a[0] * b[4] + a[2] * b[5] + a[4],
            a[1] * b[4] + a[3] * b[5] + a[5],
        ])
    }

    fn translate(tx: f32, ty: f32) -> Mat {
        Mat([1.0, 0.0, 0.0, 1.0, tx, ty])
    }

    fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        let m = self.0;
        (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
    }
}

#[derive(Debug, Clone)]
struct Run {
    x0: f32,
    baseline: f32, // top-down (already flipped)
    x1: f32,
    size: f32,
    text: String,
}

#[derive(Debug, Clone)]
struct Line {
    x0: f32,
    baseline: f32,
    x1: f32,
    size: f32,
    text: String,
}

#[derive(Debug, Clone)]
struct PdfBlock {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    size: f32,
    text: String,
}

// ---------------------------------------------------------------- fonts

/// Text-showing state: the graphics/text parameters `show_text` needs.
struct ShowState<'a, 'b> {
    fonts: &'a HashMap<Vec<u8>, FontInfo<'b>>,
    ctm: Mat,
    font: Option<Vec<u8>>,
    font_size: f32,
    char_spacing: f32,
    word_spacing: f32,
    hscale: f32,
    origin_x: f32,
    top_y: f32,
}

fn show_text(bytes: &[u8], tm: &mut Mat, state: &mut ShowState<'_, '_>, runs: &mut Vec<Run>) {
    let Some(name) = state.font.as_ref() else { return };
    let Some(info) = state.fonts.get(name) else { return };
    // Map three text-space points through Tm x CTM: origin, one em right, one em up.
    let (ox, oy) = tm.apply(0.0, 0.0);
    let (px, py) = state.ctm.apply(ox, oy);
    let (rx, ry) = tm.apply(1.0, 0.0);
    let (prx, pry) = state.ctm.apply(rx, ry);
    let (ux, uy) = tm.apply(0.0, 1.0);
    let (pux, puy) = state.ctm.apply(ux, uy);
    let adv_scale = ((prx - px).powi(2) + (pry - py).powi(2)).sqrt();
    let size_scale = ((pux - px).powi(2) + (puy - py).powi(2)).sqrt();
    let text = info.decode(bytes);
    let glyph_count = if info.two_byte { bytes.len().div_ceil(2) } else { bytes.len() };
    let mut advance = info.width(bytes) * state.font_size * state.hscale;
    advance += state.char_spacing * glyph_count as f32 * state.hscale;
    advance += state.word_spacing * bytes.iter().filter(|&&b| b == b' ').count() as f32 * state.hscale;
    let size = state.font_size * size_scale;
    let x0 = px - state.origin_x;
    let x1 = x0 + advance * adv_scale;
    runs.push(Run { x0, baseline: state.top_y - py, x1, size, text });
    *tm = tm.mul(Mat::translate(advance, 0.0));
}

struct FontInfo<'a> {
    encoding: Option<Encoding<'a>>,
    widths: Vec<f32>, // glyph widths in 1/1000 em, indexed by code - first_char
    cid_widths: HashMap<i64, f32>,
    first_char: i64,
    missing_width: f32,
    two_byte: bool,
}

impl FontInfo<'_> {
    fn width(&self, bytes: &[u8]) -> f32 {
        let mut total = 0.0;
        if self.two_byte {
            for chunk in bytes.chunks(2) {
                let code = if chunk.len() == 2 { (chunk[0] as i64) * 256 + chunk[1] as i64 } else { chunk[0] as i64 };
                total += self.width_for_code(code);
            }
        } else {
            for &b in bytes {
                total += self.width_for_code(b as i64);
            }
        }
        total / 1000.0
    }

    fn width_for_code(&self, code: i64) -> f32 {
        if let Some(&w) = self.cid_widths.get(&code) {
            if w > 0.0 {
                return w;
            }
        }
        let idx = code - self.first_char;
        if idx >= 0 && (idx as usize) < self.widths.len() && self.widths[idx as usize] > 0.0 {
            self.widths[idx as usize]
        } else {
            self.missing_width
        }
    }

    fn decode(&self, bytes: &[u8]) -> String {
        match &self.encoding {
            Some(enc) => enc.bytes_to_string(bytes).unwrap_or_else(|_| encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned()),
            None => encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned(),
        }
    }
}

fn obj_f32(o: &Object) -> Option<f32> {
    o.as_float().or_else(|_| o.as_i64().map(|i| i as f32)).ok()
}

fn deref<'a>(doc: &'a PdfDoc, obj: &'a Object) -> Option<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

fn parse_cid_widths(doc: &PdfDoc, font: &Dictionary) -> (HashMap<i64, f32>, Option<f32>) {
    let mut map = HashMap::new();
    let mut dw: Option<f32> = None;
    let Some(desc_arr) = font.get(b"DescendantFonts").ok().and_then(|o| deref(doc, o)).and_then(|o| o.as_array().ok()) else {
        return (map, dw);
    };
    let Some(desc_dict) = desc_arr.first().and_then(|o| deref(doc, o)).and_then(|o| o.as_dict().ok()) else {
        return (map, dw);
    };
    if let Some(d) = desc_dict.get(b"DW").ok().and_then(obj_f32).filter(|v| *v > 0.0) {
        dw = Some(d);
    }
    let Some(w_arr) = desc_dict.get(b"W").ok().and_then(|o| deref(doc, o)).and_then(|o| o.as_array().ok()) else {
        return (map, dw);
    };
    let mut i = 0;
    while i + 1 < w_arr.len() {
        let Some(first) = w_arr[i].as_i64().ok() else {
            i += 1;
            continue;
        };
        if let Some(arr) = deref(doc, &w_arr[i + 1]).and_then(|o| o.as_array().ok()) {
            for (off, w) in arr.iter().enumerate() {
                if let Some(val) = obj_f32(w) {
                    map.insert(first + off as i64, val);
                }
            }
            i += 2;
        } else if i + 2 < w_arr.len() {
            if let (Ok(last), Some(val)) = (w_arr[i + 1].as_i64(), obj_f32(&w_arr[i + 2])) {
                let span = (last - first).clamp(0, 4096);
                for c in first..=first + span {
                    map.insert(c, val);
                }
            }
            i += 3;
        } else {
            break;
        }
    }
    (map, dw)
}

fn font_info<'a>(doc: &'a PdfDoc, font: &'a Dictionary) -> FontInfo<'a> {
    let encoding = font.get_font_encoding(doc).ok();
    let subtype = font.get(b"Subtype").and_then(Object::as_name).map(|n| String::from_utf8_lossy(n).to_string()).unwrap_or_default();
    let two_byte = subtype == "Type0";
    let first_char = font.get(b"FirstChar").and_then(Object::as_i64).unwrap_or(0);
    let widths = font
        .get(b"Widths")
        .ok()
        .and_then(|o| deref(doc, o))
        .and_then(|o| o.as_array().ok())
        .map(|arr| arr.iter().map(|o| obj_f32(o).unwrap_or(0.0)).collect())
        .unwrap_or_default();
    let (cid_widths, cid_dw) = if two_byte { parse_cid_widths(doc, font) } else { (HashMap::new(), None) };
    let missing_width = font
        .get(b"FontDescriptor")
        .ok()
        .and_then(|o| deref(doc, o))
        .and_then(|o| o.as_dict().ok())
        .and_then(|d| d.get(b"MissingWidth").ok())
        .and_then(obj_f32)
        .filter(|v| *v > 0.0)
        .or(cid_dw)
        .unwrap_or(500.0);
    FontInfo { encoding, widths, cid_widths, first_char, missing_width, two_byte }
}

// ---------------------------------------------------------------- page text

struct PageText {
    width: f32,
    height: f32,
    blocks: Vec<PdfBlock>,
    runs: Vec<Run>, // every run on the page, for the first-page title heuristic
    text_len: usize,
}

fn page_box(doc: &PdfDoc, page_id: ObjectId) -> (f32, f32, f32, f32) {
    let mut cur = Some(page_id);
    for _ in 0..16 {
        let Some(id) = cur else { break };
        let Ok(dict) = doc.get_dictionary(id) else { break };
        if let Some(arr) = dict
            .get(b"MediaBox")
            .ok()
            .and_then(|o| deref(doc, o))
            .and_then(|o| o.as_array().ok())
        {
            let nums: Vec<f32> = arr.iter().filter_map(obj_f32).collect();
            if nums.len() == 4 {
                return (nums[0], nums[1], nums[2], nums[3]);
            }
        }
        cur = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    (0.0, 0.0, 595.0, 842.0)
}

fn fonts_from_resources<'a>(doc: &'a PdfDoc, res: &'a Dictionary) -> HashMap<Vec<u8>, FontInfo<'a>> {
    let mut out = HashMap::new();
    let Some(font_dict) = res.get(b"Font").ok().and_then(|o| deref(doc, o)).and_then(|o| o.as_dict().ok()) else {
        return out;
    };
    for (name, obj) in font_dict.iter() {
        if let Some(d) = deref(doc, obj).and_then(|o| o.as_dict().ok()) {
            out.insert(name.clone(), font_info(doc, d));
        }
    }
    out
}

fn xobject_from_resources<'a>(doc: &'a PdfDoc, res: Option<&'a Dictionary>, name: &[u8]) -> Option<&'a lopdf::Stream> {
    let res = res?;
    let xobjs = res.get(b"XObject").ok().and_then(|o| deref(doc, o)).and_then(|o| o.as_dict().ok())?;
    let obj = xobjs.get(name).ok()?;
    deref(doc, obj).and_then(|o| o.as_stream().ok())
}

#[allow(clippy::too_many_arguments)]
fn run_ops<'a>(
    doc: &'a PdfDoc,
    ops: Vec<Operation>,
    fonts: &HashMap<Vec<u8>, FontInfo<'a>>,
    resources: Option<&'a Dictionary>,
    init_ctm: Mat,
    origin_x: f32,
    top_y: f32,
    runs: &mut Vec<Run>,
    depth: usize,
) {
    let mut ctm = init_ctm;
    let mut stack: Vec<(Mat, f32, f32, f32, f32, f32, Option<Vec<u8>>)> = Vec::new();
    let mut tm = Mat::IDENTITY;
    let mut tlm = Mat::IDENTITY;
    let mut font: Option<Vec<u8>> = None;
    let mut font_size = 0.0f32;
    let mut char_spacing = 0.0f32;
    let mut word_spacing = 0.0f32;
    let mut hscale = 1.0f32;
    let mut leading = 0.0f32;

    let mut show = ShowState {
        fonts,
        ctm,
        font: None,
        font_size: 0.0,
        char_spacing: 0.0,
        word_spacing: 0.0,
        hscale: 1.0,
        origin_x,
        top_y,
    };

    for Operation { operator, operands } in ops {
        match operator.as_str() {
            "q" => stack.push((ctm, font_size, char_spacing, word_spacing, hscale, leading, font.clone())),
            "Q" => {
                if let Some((c, s, tc, tw, tz, tl, f)) = stack.pop() {
                    ctm = c;
                    font_size = s;
                    char_spacing = tc;
                    word_spacing = tw;
                    hscale = tz;
                    leading = tl;
                    font = f;
                    show.ctm = c;
                    show.font = font.clone();
                    show.font_size = s;
                    show.char_spacing = tc;
                    show.word_spacing = tw;
                    show.hscale = tz;
                }
            }
            "cm" => {
                if operands.len() >= 6 {
                    let v: Vec<f32> = operands.iter().take(6).map(|o| obj_f32(o).unwrap_or(0.0)).collect();
                    ctm = ctm.mul(Mat([v[0], v[1], v[2], v[3], v[4], v[5]]));
                    show.ctm = ctm;
                }
            }
            "Do" if depth < 8 => {
                if let Some(name) = operands.first().and_then(|o| o.as_name().ok()) {
                    if let Some(stream) = xobject_from_resources(doc, resources, name) {
                        let is_form = stream
                            .dict
                            .get(b"Subtype")
                            .and_then(Object::as_name)
                            .map(|s| s == b"Form")
                            .unwrap_or(false);
                        if is_form {
                            let form_mat = stream
                                .dict
                                .get(b"Matrix")
                                .ok()
                                .and_then(|o| deref(doc, o))
                                .and_then(|o| o.as_array().ok())
                                .map(|a| a.iter().filter_map(obj_f32).collect::<Vec<_>>())
                                .filter(|v| v.len() == 6)
                                .map(|v| Mat([v[0], v[1], v[2], v[3], v[4], v[5]]))
                                .unwrap_or(Mat::IDENTITY);
                            let form_res = stream
                                .dict
                                .get(b"Resources")
                                .ok()
                                .and_then(|o| deref(doc, o))
                                .and_then(|o| o.as_dict().ok())
                                .or(resources);
                            let form_fonts = form_res.map(|r| fonts_from_resources(doc, r)).unwrap_or_default();
                            if let Ok(decoded) = stream.decompressed_content() {
                                if let Ok(content) = lopdf::content::Content::decode(&decoded) {
                                    let use_fonts = if form_fonts.is_empty() { fonts } else { &form_fonts };
                                    run_ops(doc, content.operations, use_fonts, form_res, ctm.mul(form_mat), origin_x, top_y, runs, depth + 1);
                                }
                            }
                        }
                    }
                }
            }
            "BT" => {
                tm = Mat::IDENTITY;
                tlm = Mat::IDENTITY;
            }
            "Tf" => {
                font = operands.first().and_then(|o| o.as_name().ok()).map(|n| n.to_vec());
                font_size = operands.get(1).and_then(obj_f32).unwrap_or(font_size);
                show.font = font.clone();
                show.font_size = font_size;
            }
            "Tm" => {
                if operands.len() >= 6 {
                    let v: Vec<f32> = operands.iter().take(6).map(|o| obj_f32(o).unwrap_or(0.0)).collect();
                    tm = Mat([v[0], v[1], v[2], v[3], v[4], v[5]]);
                    tlm = tm;
                }
            }
            "Td" | "TD" => {
                let tx = operands.first().and_then(obj_f32).unwrap_or(0.0);
                let ty = operands.get(1).and_then(obj_f32).unwrap_or(0.0);
                if operator == "TD" {
                    leading = -ty;
                }
                tlm = tlm.mul(Mat::translate(tx, ty));
                tm = tlm;
            }
            "T*" => {
                tlm = tlm.mul(Mat::translate(0.0, -leading));
                tm = tlm;
            }
            "TL" => leading = operands.first().and_then(obj_f32).unwrap_or(leading),
            "Tc" => {
                char_spacing = operands.first().and_then(obj_f32).unwrap_or(char_spacing);
                show.char_spacing = char_spacing;
            }
            "Tw" => {
                word_spacing = operands.first().and_then(obj_f32).unwrap_or(word_spacing);
                show.word_spacing = word_spacing;
            }
            "Tz" => {
                hscale = operands.first().and_then(obj_f32).unwrap_or(100.0) / 100.0;
                show.hscale = hscale;
            }
            "Tj" => {
                if let Some(Object::String(bytes, _)) = operands.first() {
                    show_text(bytes, &mut tm, &mut show, runs);
                }
            }
            "'" => {
                tlm = tlm.mul(Mat::translate(0.0, -leading));
                tm = tlm;
                if let Some(Object::String(bytes, _)) = operands.first() {
                    show_text(bytes, &mut tm, &mut show, runs);
                }
            }
            "\"" => {
                word_spacing = operands.first().and_then(obj_f32).unwrap_or(word_spacing);
                char_spacing = operands.get(1).and_then(obj_f32).unwrap_or(char_spacing);
                show.word_spacing = word_spacing;
                show.char_spacing = char_spacing;
                tlm = tlm.mul(Mat::translate(0.0, -leading));
                tm = tlm;
                if let Some(Object::String(bytes, _)) = operands.get(2) {
                    show_text(bytes, &mut tm, &mut show, runs);
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = operands.first() {
                    for item in items {
                        match item {
                            Object::String(bytes, _) => show_text(bytes, &mut tm, &mut show, runs),
                            Object::Integer(i) => {
                                let dx = -(*i as f32) / 1000.0 * font_size * hscale;
                                tm = tm.mul(Mat::translate(dx, 0.0));
                            }
                            Object::Real(r) => {
                                let dx = -(*r) / 1000.0 * font_size * hscale;
                                tm = tm.mul(Mat::translate(dx, 0.0));
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_page(doc: &PdfDoc, page_id: ObjectId) -> PageText {
    let (bx0, by0, bx1, ty1) = page_box(doc, page_id);
    let width = (bx1 - bx0).abs().max(1.0);
    let height = (ty1 - by0).abs().max(1.0);

    let fonts: HashMap<Vec<u8>, FontInfo<'_>> = match doc.get_page_fonts(page_id) {
        Ok(map) => map.into_iter().map(|(name, dict)| (name, font_info(doc, dict))).collect(),
        Err(_) => HashMap::new(),
    };
    let page_resources = doc
        .get_page_resources(page_id)
        .ok()
        .and_then(|(opt, _)| opt);

    let mut runs: Vec<Run> = Vec::new();
    let Ok(content) = doc.get_and_decode_page_content(page_id) else {
        return PageText { width, height, blocks: Vec::new(), runs, text_len: 0 };
    };

    run_ops(doc, content.operations, &fonts, page_resources, Mat::IDENTITY, bx0, ty1, &mut runs, 0);

    let text_len = runs.iter().map(|r| r.text.trim().chars().count()).sum();
    let blocks = group_blocks(&runs, width);
    if std::env::var("LORELEI_PDF_DEBUG").is_ok() {
        for r in runs.iter().take(8) {
            eprintln!("run x0={:.1} x1={:.1} base={:.1} size={:.1} {:?}", r.x0, r.x1, r.baseline, r.size, r.text);
        }
        for b in blocks.iter().take(4) {
            eprintln!("block y0={:.1} y1={:.1} x0={:.1} {:?}", b.y0, b.y1, b.x0, b.text);
        }
    }
    PageText { width, height, blocks, runs, text_len }
}

fn group_blocks(runs: &[Run], page_width: f32) -> Vec<PdfBlock> {
    let mut sorted: Vec<&Run> = runs.iter().filter(|r| !r.text.trim().is_empty()).collect();
    sorted.sort_by(|a, b| a.baseline.partial_cmp(&b.baseline).unwrap_or(std::cmp::Ordering::Equal).then(a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal)));

    let mut lines: Vec<Line> = Vec::new();
    for run in sorted {
        if let Some(line) = lines.last_mut() {
            let same_row = (line.baseline - run.baseline).abs() <= 1.5f32.max(0.25 * run.size);
            let gap = run.x0 - line.x1;
            // Do not merge across a wide horizontal gutter so 2-column layouts stay split for `order_blocks`.
            let max_gap = (run.size * 3.0).max(page_width * 0.04);
            if same_row && gap <= max_gap {
                if gap > 0.2 * run.size && !line.text.ends_with(' ') {
                    line.text.push(' ');
                }
                line.text.push_str(&run.text);
                line.x1 = line.x1.max(run.x1);
                line.x0 = line.x0.min(run.x0);
                line.size = line.size.max(run.size);
                continue;
            }
        }
        lines.push(Line { x0: run.x0, baseline: run.baseline, x1: run.x1, size: run.size, text: run.text.clone() });
    }

    let mut blocks: Vec<PdfBlock> = Vec::new();
    for line in lines {
        let line_top = line.baseline - 0.75 * line.size;
        let line_bottom = line.baseline + 0.25 * line.size;
        if let Some(prev) = blocks.last_mut() {
            let gap = line_top - prev.y1;
            let size_ok = (line.size - prev.size).abs() <= 0.6;
            let x_ok = (line.x0 - prev.x0).abs() <= 20.0 || (line.x0 - prev.x0) < 0.0;
            if size_ok && x_ok && gap <= 0.55 * line.size && gap > -1.5 * line.size {
                prev.text.push('\n');
                prev.text.push_str(&line.text);
                prev.x0 = prev.x0.min(line.x0);
                prev.x1 = prev.x1.max(line.x1);
                prev.y1 = prev.y1.max(line_bottom);
                prev.size = prev.size.max(line.size);
                continue;
            }
        }
        blocks.push(PdfBlock { x0: line.x0, y0: line_top, x1: line.x1, y1: line_bottom, size: line.size, text: line.text });
    }
    blocks
}

// ---------------------------------------------------------------- heuristics

static PAGE_NUM_DIGITS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(page\s*)?\d{1,6}(\s*(of|/)\s*\d+)?$").unwrap());
static PAGE_NUM_ROMAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(page\s*)?(m{0,3}(cm|cd|d?c{0,3})(xc|xl|l?x{0,3})(ix|iv|v?i{0,3}))$").unwrap()
});

fn is_page_num(text: &str, in_margin: bool) -> bool {
    if PAGE_NUM_DIGITS.is_match(text) {
        return true;
    }
    in_margin && !text.is_empty() && PAGE_NUM_ROMAN.is_match(text)
}
static REF_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(references|bibliography|works cited|literature cited)$").unwrap());
static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());
static ARXIV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\barXiv:\d{4}\.\d{4,5}").unwrap());
static EMAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@[\w-]+\.\w+").unwrap());
static VENUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,2}(st|nd|rd|th) (Conference|Annual|International)").unwrap());
static FIGURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(figure|fig\.|table)\s*\d+[.:]").unwrap());
static NUMBERED_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+(\.\d+)*\.?|[IVX]+\.)\s+[A-Z][^.]{2,60}$").unwrap());
static MATH_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[=+<>∑∏√∈≤≥]").unwrap());
/// Python's `[=+<>∑∏√∈≤≥]|\d{2,}` in the heading test.
static MATH_OR_DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[=+<>∑∏√∈≤≥]|\d{2,}").unwrap());
static MATH_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\W\d\sA-Za-z\p{Greek}]{0,60}$").unwrap());
static CHAPTER_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(\d+\.?\s|[IVX]+\.\s|abstract$|introduction$|conclusions?$|references$|appendix)").unwrap()
});
static ABSTRACT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^abstract$").unwrap());

fn norm_line(s: &str) -> String {
    DIGITS.replace_all(s.trim().to_lowercase().as_str(), "#").to_string()
}

/// Reading order for one or two columns: full-width blocks split the page into bands.
fn order_blocks(blocks: &[PdfBlock], width: f32) -> Vec<&PdfBlock> {
    let mid = width / 2.0;
    let mut sorted: Vec<&PdfBlock> = blocks.iter().collect();
    sorted.sort_by(|a, b| {
        (a.y0.round() as i64, a.x0).partial_cmp(&(b.y0.round() as i64, b.x0)).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut bands: Vec<Vec<&PdfBlock>> = Vec::new();
    let mut band: Vec<&PdfBlock> = Vec::new();
    for b in sorted {
        if b.x1 - b.x0 > width * 0.62 {
            if !band.is_empty() {
                bands.push(std::mem::take(&mut band));
            }
            bands.push(vec![b]);
        } else {
            band.push(b);
        }
    }
    if !band.is_empty() {
        bands.push(band);
    }

    let mut out: Vec<&PdfBlock> = Vec::new();
    for band in bands {
        let left: Vec<&PdfBlock> = band.iter().copied().filter(|b| (b.x0 + b.x1) / 2.0 < mid).collect();
        let right: Vec<&PdfBlock> = band.iter().copied().filter(|b| (b.x0 + b.x1) / 2.0 >= mid).collect();
        let two_col = !left.is_empty()
            && !right.is_empty()
            && left.iter().map(|b| b.x1).fold(f32::MIN, f32::max) < mid + width * 0.08;
        if two_col {
            let mut l = left;
            let mut r = right;
            l.sort_by(|a, b| a.y0.partial_cmp(&b.y0).unwrap_or(std::cmp::Ordering::Equal));
            r.sort_by(|a, b| a.y0.partial_cmp(&b.y0).unwrap_or(std::cmp::Ordering::Equal));
            out.extend(l);
            out.extend(r);
        } else {
            let mut all = band;
            all.sort_by(|a, b| {
                (a.y0, a.x0).partial_cmp(&(b.y0, b.x0)).unwrap_or(std::cmp::Ordering::Equal)
            });
            out.extend(all);
        }
    }
    out
}

fn pdf_string(obj: &Object) -> String {
    let Ok(bytes) = obj.as_str() else { return String::new() };
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..].chunks(2).map(|c| if c.len() == 2 { u16::from_be_bytes([c[0], c[1]]) } else { 0 }).collect();
        String::from_utf16_lossy(&units)
    } else {
        encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned()
    }
}

fn doc_meta(doc: &PdfDoc, key: &[u8]) -> String {
    let Some(info) = doc.trailer.get(b"Info").ok() else { return String::new() };
    let dict = match info {
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Dictionary(d) => Some(d),
        _ => None,
    };
    dict.and_then(|d| d.get(key).ok()).map(pdf_string).unwrap_or_default()
}

pub fn from_pdf(data: &[u8], filename: &str) -> ImportResult<Doc> {
    let doc = PdfDoc::load_mem(data).map_err(|_| ImportError::new("Could not open that PDF (FileDataError)."))?;
    if doc.is_encrypted() {
        return Err(ImportError::new("That PDF is password-protected."));
    }
    let title_meta = clean(&doc_meta(&doc, b"Title"));
    let author = clean(&doc_meta(&doc, b"Author"));
    let stem = std::path::Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().replace('_', " "))
        .unwrap_or_default();
    let mut title = if title_meta.is_empty() {
        if stem.is_empty() { "Untitled PDF".to_string() } else { stem.clone() }
    } else {
        title_meta.clone()
    };

    let pages_map: BTreeMap<u32, ObjectId> = doc.get_pages();
    let mut pages: Vec<PageText> = Vec::new();
    let mut total_text = 0usize;
    for (_, page_id) in pages_map.iter() {
        let page = extract_page(&doc, *page_id);
        total_text += page.text_len;
        pages.push(page);
    }

    // Image-only PDFs: PyMuPDF would OCR here. OCR is out of scope for v1.
    if total_text < 25 {
        return Err(ImportError::new(
            "That PDF has no text layer (it looks scanned). OCR is not supported yet.",
        ));
    }

    if title.is_empty() || title.to_lowercase() == "untitled" || title.to_lowercase() == "microsoft word" || title.chars().count() < 3 {
        title = if stem.is_empty() { "Untitled PDF".to_string() } else { stem };
    }
    // Prefer the first page's largest horizontal text as the title when metadata is junk.
    if title_meta.is_empty() || title_meta.chars().count() < 4 {
        if let Some(first) = pages.first() {
            let mut spans: Vec<(f32, &str)> = first
                .runs
                .iter()
                .filter(|r| !r.text.trim().is_empty() && !ARXIV.is_match(&r.text))
                .map(|r| (r.size, r.text.as_str()))
                .collect();
            if !spans.is_empty() {
                spans.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                let top = spans[0].0;
                let cand = clean(&spans.iter().filter(|(sz, _)| *sz >= top - 0.5).map(|(_, t)| *t).collect::<Vec<_>>().join(" "));
                if (4..=160).contains(&cand.chars().count()) {
                    title = cand;
                }
            }
        }
    }

    // Running headers and footers: a line in the top/bottom margin on enough pages.
    let n = pages.len().max(1);
    let mut edge_counts: HashMap<String, usize> = HashMap::new();
    for page in &pages {
        for b in &page.blocks {
            if b.y0 < page.height * 0.09 || b.y1 > page.height * 0.91 {
                *edge_counts.entry(norm_line(&b.text)).or_insert(0) += 1;
            }
        }
    }
    let threshold = 3.max(((n as f32) * 0.3).ceil() as usize);
    let repeated: Vec<String> = edge_counts.iter().filter(|(_, c)| **c >= threshold).map(|(k, _)| k.clone()).collect();

    let mut blocks: Vec<Block> = Vec::new();
    let mut in_refs = false;
    let has_abstract = pages.iter().take(2).any(|p| p.blocks.iter().any(|b| ABSTRACT.is_match(&clean(&b.text))));
    let mut front = has_abstract;

    for (page_no, page) in pages.iter().enumerate() {
        for b in order_blocks(&page.blocks, page.width) {
            let raw = b.text.as_str();
            let in_margin = b.y0 < page.height * 0.12 || b.y1 > page.height * 0.88;
            if (b.y0 < page.height * 0.09 || b.y1 > page.height * 0.91) && repeated.iter().any(|r| *r == norm_line(raw)) {
                continue;
            }
            let text = clean(raw);
            if text.is_empty() || is_page_num(&text, in_margin) {
                continue;
            }
            if ABSTRACT.is_match(&text) {
                front = false;
            } else if front && page_no <= 1 {
                if text == title {
                    blocks.push(Block::h(text));
                } else {
                    blocks.push(Block::p(text).skipped());
                }
                continue;
            }
            if ARXIV.is_match(&text) && text.chars().count() < 80 {
                continue;
            }
            if EMAIL.is_match(&text) && text.chars().count() < 160 {
                blocks.push(Block::p(text).skipped()); // author / contact lines
                continue;
            }
            if text.starts_with(|c: char| matches!(c, '∗' | '*' | '†' | '‡' | '§' | '¶')) || VENUE.is_match(&text) {
                blocks.push(Block::p(text).skipped()); // footnotes and venue lines
                continue;
            }
            if FIGURE.is_match(&text) {
                blocks.push(Block::p(text).skipped());
                continue;
            }
            let short = text.chars().count() < 70
                && !text.ends_with(|c: char| matches!(c, '.' | ',' | ';' | ':'))
                && text.split_whitespace().count() <= 9;
            let numbered_head = NUMBERED_HEAD.is_match(&text);
            if REF_HEAD.is_match(&text) {
                in_refs = true;
                blocks.push(Block::h(text));
                continue;
            }
            let first_upper = text.chars().next().map(|c| c.is_uppercase()).unwrap_or(false);
            if numbered_head
                || (short
                    && first_upper
                    && !in_refs
                    && text.chars().count() > 3
                    && !MATH_OR_DIGITS.is_match(&text))
            {
                blocks.push(Block::h(text).skipped_if(in_refs));
                continue;
            }
            if MATH_BLOCK.is_match(&text) && MATH_CHARS.is_match(&text) && text.chars().count() < 60 {
                blocks.push(Block::p(text).skipped()); // display equations
                continue;
            }
            // A block that continues mid-sentence from the previous one (page or column break).
            let continues = blocks
                .last()
                .map(|last| {
                    last.kind == super::model::BlockKind::P
                        && !last.skip
                        && !last.text.ends_with(['.', '!', '?', '"', '”', '’', ':', ')'])
                        && text.chars().next().map(|c| c.is_lowercase()).unwrap_or(false)
                })
                .unwrap_or(false);
            if continues {
                if let Some(last) = blocks.last_mut() {
                    last.text.push(' ');
                    last.text.push_str(&text);
                }
                continue;
            }
            blocks.push(Block::p(text).skipped_if(in_refs));
        }
    }

    if !blocks.iter().any(|b| b.kind != super::model::BlockKind::H && !b.skip) {
        return Err(ImportError::new("No readable text found in that PDF."));
    }

    // Headings found by the size heuristic are noisy; split chapters only at
    // numbered headings or obvious section words.
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut cur = Chapter::new(title.clone(), Vec::new());
    for b in blocks {
        let split = b.kind == super::model::BlockKind::H
            && CHAPTER_HEAD.is_match(&b.text)
            && cur.blocks.iter().any(|x| x.kind == super::model::BlockKind::P || x.text == title);
        if split {
            chapters.push(cur);
            cur = Chapter::new(b.text.chars().take(90).collect::<String>(), vec![b]);
        } else {
            cur.blocks.push(b);
        }
    }
    if !cur.blocks.is_empty() {
        chapters.push(cur);
    }

    Ok(Doc { title, author, kind: DocKind::Pdf, cover: None, cover_ext: "png".to_string(), chapters, ..Doc::default() })
}
