//! Scan pages: photographs or scans of printed pages become one readable document.
//!
//! The port of `ref-python/features/scan.py`. Tesseract and numpy are gone: text is
//! recognised with the pure-Rust `ocrs` engine (rten inference, Latin script). The two
//! models are not bundled; the first scan downloads them (about 12 MB) into
//! `feature_dir("scan")/models`, verifies their sha256 and reuses them offline afterwards.
//!
//! The page pipeline keeps what the Python did where it is cheap in pure Rust: lighting
//! flattening, contrast stretch, skew estimation by projection profile, deskew, a width
//! cap for recognition, then the paragraph rebuild (hyphen joins, running-head removal by
//! repetition across pages, headings by line height), page order and a first-page cover.
//!
//! Scanned PDFs work when each page is a JPEG image (the `DCTDecode` image XObject that
//! scanners embed): lopdf hands back the JPEG bytes and the same image path reads them.
//! A PDF whose pages are not JPEG images (e.g. Flate/CCITT bitmaps) keeps a clear error.
//!
//! Not ported: tesseract's orientation detector (quarter turns) and its per-word
//! confidence. ocrs assumes upright Latin text and exposes no confidence, so `rotate`
//! is always 0 and per-page `conf` is 0 (unknown); the paragraph heuristics do not depend
//! on confidence.

use super::kit::{BoxFuture, Kit, Plugin, Progress, Reply, Request};
use crate::import::{Block, BlockKind, Chapter, Doc, DocKind, ImportError};
use futures::StreamExt;
use image::imageops::FilterType;
use image::{DynamicImage, GrayImage, ImageFormat};
use lopdf::{Dictionary, Document as PdfDoc, Object, ObjectId};
use ocrs::{ImageSource, OcrEngine, OcrEngineParams, TextItem};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_PAGES: usize = 50;
const MAX_PAGE_BYTES: usize = 25 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 90 * 1024 * 1024;
const IMAGE_EXT: [&str; 3] = ["png", "jpg", "jpeg"];
/// A phone photo is far larger than the recogniser needs; cap the working image.
const WORK_MAX_SIDE: u32 = 2400;
/// Recognition is run on a page no wider than this (~200 dpi on A4).
const OCR_MAX_WIDE: u32 = 1650;

/// The two ocrs models. They live on the same S3 host the crate documents; the `.rten`
/// files are no longer served there (HTTP 403), so the `.onnx` files are used instead.
/// rten loads both formats; total is 12.2 MB.
struct ModelSpec {
    file: &'static str,
    url: &'static str,
    sha256: &'static str,
    label: &'static str,
    mb: f64,
}

const MODELS: [ModelSpec; 2] = [
    ModelSpec {
        file: "text-detection.onnx",
        url: "https://ocrs-models.s3-accelerate.amazonaws.com/text-detection.onnx",
        sha256: "a917b23dbd9524b465df7e922641b3ff2981623df4ded5a0234004ef2fee7cfe",
        label: "text-detection model",
        mb: 2.4,
    },
    ModelSpec {
        file: "text-recognition.onnx",
        url: "https://ocrs-models.s3-accelerate.amazonaws.com/text-recognition.onnx",
        sha256: "86c145c2edb96c8caed5b1ebb8f44d706408922211451c309c625157dd6061c5",
        label: "text-recognition model",
        mb: 9.7,
    },
];

pub fn plugin() -> Plugin {
    Plugin { name: "scan", title: "Scan pages", web: true, css: true, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", ["langs"]) => Reply::ok(json!({
                "langs": ["eng"],
                "only_eng": true,
                "osd": false,
                "download_mb": 12,
            })),
            ("POST", []) => upload(kit, &req).await,
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- upload route

#[derive(Clone)]
struct SavedPage {
    path: PathBuf,
    /// The name shown in the page list and used for the title hint.
    name: String,
}

fn batch_dir(kit: &Kit, batch: &str) -> PathBuf {
    let p = kit.feature_dir("scan").join("batches").join(batch);
    let _ = std::fs::create_dir_all(&p);
    p
}

/// Batches are temporary; a finished or abandoned one should not hold disk.
fn sweep_old_batches(kit: &Kit) {
    let root = kit.feature_dir("scan").join("batches");
    let cutoff = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0).saturating_sub(6 * 3600);
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let p = entry.path();
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() < cutoff)
                .unwrap_or(false);
            if old && p.is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
}

fn new_batch_id() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut b = [0u8; 3];
    crate::store::getrandom(&mut b);
    format!("{secs}-{}", hex::encode(b))
}

fn looks_like_image(data: &[u8]) -> bool {
    data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) || data.starts_with(&[0xff, 0xd8, 0xff])
}

fn looks_like_unsupported_image(data: &[u8]) -> bool {
    data.starts_with(b"BM")
        || data.starts_with(b"GIF8")
        || data.starts_with(&[0x49, 0x49, 0x2a, 0x00])
        || data.starts_with(&[0x4d, 0x4d, 0x00, 0x2a])
        || (data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WEBP")
        || (data.len() >= 8 && &data[4..8] == b"ftyp")
}

/// Test-only seam: lets the route test exercise the job and document wiring without
/// downloading models or running OCR (the Python test stubs the same two steps).
fn is_fake(body: &Value) -> bool {
    #[cfg(test)]
    {
        body.get("fake").and_then(|v| v.as_bool()).unwrap_or(false)
    }
    #[cfg(not(test))]
    {
        let _ = body;
        false
    }
}

async fn upload(kit: &Kit, req: &Request<'_>) -> Reply {
    if req.files.is_empty() {
        return Reply::err(400, "Send one or more page images, or a PDF of scans.");
    }
    sweep_old_batches(kit);
    let batch = new_batch_id();
    let folder = batch_dir(kit, &batch);
    let mut saved: Vec<SavedPage> = Vec::new();
    let mut total = 0usize;

    for (name, data) in &req.files {
        total += data.len();
        if total > MAX_TOTAL_BYTES {
            let _ = std::fs::remove_dir_all(&folder);
            return Reply::err(413, "Those pages are larger than 90 MB together.");
        }
        let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if data.starts_with(b"%PDF") || ext == "pdf" {
            let jpegs = match pdf_page_images(data) {
                Ok(v) => v,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&folder);
                    return Reply::err(422, e.0);
                }
            };
            let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "scan".into());
            for (j, jpeg) in jpegs.into_iter().enumerate() {
                if saved.len() >= MAX_PAGES {
                    let _ = std::fs::remove_dir_all(&folder);
                    return Reply::err(422, format!("Scans are limited to {MAX_PAGES} pages."));
                }
                let path = folder.join(format!("{:03}.jpg", saved.len() + 1));
                if std::fs::write(&path, jpeg).is_err() {
                    let _ = std::fs::remove_dir_all(&folder);
                    return Reply::err(500, "Could not save that page. Try again.");
                }
                saved.push(SavedPage { path, name: format!("{stem} p{}", j + 1) });
            }
            continue;
        }
        if data.len() > MAX_PAGE_BYTES {
            let _ = std::fs::remove_dir_all(&folder);
            return Reply::err(413, format!("“{name}” is larger than 25 MB."));
        }
        if !looks_like_image(data) {
            let _ = std::fs::remove_dir_all(&folder);
            if looks_like_unsupported_image(data) {
                return Reply::err(422, format!("“{name}” is in an unsupported image format. Use JPEG, PNG, or a scanned PDF."));
            }
            return Reply::err(422, format!("“{name}” is not a page image."));
        }
        if saved.len() >= MAX_PAGES {
            let _ = std::fs::remove_dir_all(&folder);
            return Reply::err(422, format!("Scans are limited to {MAX_PAGES} pages."));
        }
        let use_ext = if IMAGE_EXT.contains(&ext.as_str()) { ext } else { "png".to_string() };
        let path = folder.join(format!("{:03}.{use_ext}", saved.len() + 1));
        if std::fs::write(&path, data).is_err() {
            let _ = std::fs::remove_dir_all(&folder);
            return Reply::err(500, "Could not save that page. Try again.");
        }
        let display = if name.trim().is_empty() { "page".to_string() } else { name.clone() };
        saved.push(SavedPage { path, name: display });
    }

    if saved.is_empty() {
        let _ = std::fs::remove_dir_all(&folder);
        return Reply::err(422, "Those files held no pages.");
    }
    let hint = title_hint(&saved);
    let fake = is_fake(req.body);
    let pages = saved.len();
    let job = start_scan_job(kit, batch.clone(), saved, hint, fake);
    Reply::ok(json!({ "job": job, "pages": pages, "batch": batch }))
}

// ---------------------------------------------------------------- job

fn start_scan_job(kit: &Kit, batch: String, saved: Vec<SavedPage>, title_hint: String, fake: bool) -> String {
    let kit2 = kit.clone();
    let folder = batch_dir(kit, &batch);
    let n = saved.len();
    let batch2 = batch.clone();
    kit.start_job("scan", None, move |progress| async move {
        let started = Instant::now();
        let result = {
            #[cfg(test)]
            {
                if fake {
                    fake_scan(&kit2, &progress, &saved, &title_hint, &batch2, n, started).await
                } else {
                    real_scan(&kit2, &progress, &saved, &title_hint, &batch2, n, started).await
                }
            }
            #[cfg(not(test))]
            {
                let _ = fake;
                real_scan(&kit2, &progress, &saved, &title_hint, &batch2, n, started).await
            }
        };
        let _ = std::fs::remove_dir_all(&folder);
        result
    })
}

async fn real_scan(
    kit: &Kit,
    progress: &Progress,
    saved: &[SavedPage],
    title_hint: &str,
    batch: &str,
    n: usize,
    started: Instant,
) -> Result<String, String> {
    let models_dir = kit.feature_dir("scan").join("models");
    progress.set("Preparing text recognition (the first scan downloads about 12 MB once)", 0.03);
    let engine = load_engine(&models_dir, |detail, fraction| {
        progress.set(detail, 0.03 + 0.10 * fraction);
    })
    .await?;

    let mut pages: Vec<Page> = Vec::with_capacity(n);
    for (i, entry) in saved.iter().enumerate() {
        progress.set(&format!("Straightening page {} of {}", i + 1, n), 0.14 + 0.30 * (i as f64) / (n.max(1) as f64));
        let bytes = std::fs::read(&entry.path)
            .map_err(|_| format!("Could not read page {} ({}). A JPEG or PNG photo works best.", i + 1, entry.name))?;
        let prepared = tokio::task::spawn_blocking(move || prepare_page(&bytes))
            .await
            .map_err(|_| "The page reader stopped unexpectedly.".to_string())?
            .map_err(|_| format!("Could not read page {} ({}). A JPEG or PNG photo works best.", i + 1, entry.name))?;

        let Prepared { gray, thumb, rotate, skew } = prepared;
        let height = gray.height() as f32;
        let eng = engine.clone();
        let lines = tokio::task::spawn_blocking(move || ocr_lines(&eng, &gray))
            .await
            .map_err(|_| "Text recognition stopped unexpectedly.".to_string())?
            .map_err(|e| format!("Text recognition failed on page {} ({}).", i + 1, e))?;

        progress.set(&format!("Read {} of {} pages", i + 1, n), 0.44 + 0.42 * ((i + 1) as f64) / (n.max(1) as f64));
        let words = lines.iter().map(|l| l.text.split_whitespace().count()).sum();
        let chars = lines.iter().map(|l| l.text.chars().count()).sum();
        let conf = mean_conf(&lines);
        pages.push(Page { lines, height, thumb, conf, words, chars, rotate, skew });
    }

    progress.set("Building the document", 0.92);
    finish_scan(kit, &pages, title_hint, batch, started)
}

/// The route test's stand-in for prepare + OCR; keeps the real geometry, document and
/// save path under test (exactly what `ref-python/tests/test_scan.py` does).
#[cfg(test)]
async fn fake_scan(
    kit: &Kit,
    progress: &Progress,
    saved: &[SavedPage],
    title_hint: &str,
    batch: &str,
    n: usize,
    started: Instant,
) -> Result<String, String> {
    let mut pages = Vec::with_capacity(n);
    for (i, entry) in saved.iter().enumerate() {
        progress.set(&format!("Reading page {}", i + 1), 0.1 + 0.5 * (i as f64) / (n.max(1) as f64));
        let stem = Path::new(&entry.path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let lines = vec![
            Line {
                text: format!("page {stem} has words in a row for reading"),
                x0: 10.0,
                y0: 10.0,
                x1: 380.0,
                y1: 30.0,
                conf: 91.0,
            },
            Line {
                text: format!("and a second line on page {stem} of the scan"),
                x0: 10.0,
                y0: 40.0,
                x1: 380.0,
                y1: 60.0,
                conf: 89.0,
            },
        ];
        pages.push(Page {
            lines,
            height: 140.0,
            thumb: TINY_PNG.to_vec(),
            conf: 90.0,
            words: 20,
            chars: 80,
            rotate: 0,
            skew: 0.0,
        });
    }
    finish_scan(kit, &pages, title_hint, batch, started)
}

fn finish_scan(kit: &Kit, pages: &[Page], title_hint: &str, batch: &str, started: Instant) -> Result<String, String> {
    let doc = build_document(pages, title_hint).map_err(|e| e.0)?;
    let confs: Vec<f64> = pages.iter().map(|p| p.conf).filter(|c| *c > 0.0).collect();
    let conf = if confs.is_empty() { 0.0 } else { round1(confs.iter().sum::<f64>() / confs.len() as f64) };
    let words: usize = pages.iter().map(|p| p.words).sum();
    let extra = json!({
        "scan": {
            "pages": pages.iter().enumerate().map(|(i, p)| page_report(p, i + 1)).collect::<Vec<_>>(),
            "conf": conf,
            "words": words,
            "langs": ["eng"],
            "ms": started.elapsed().as_millis() as u64,
            "batch": batch,
        }
    });
    let row = kit.save_new_doc(&doc, Some(extra))?;
    let id = row.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if id.is_empty() {
        return Err("The scanned document could not be saved.".to_string());
    }
    Ok(id)
}

// ---------------------------------------------------------------- models

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

static ENGINE_CACHE: LazyLock<std::sync::Mutex<HashMap<PathBuf, Arc<OcrEngine>>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
static MODEL_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
static MODEL_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

/// Load the engine, downloading and checking each model once. `on` reports download
/// detail and a 0..1 fraction of the model phase.
async fn load_engine(dir: &Path, mut on: impl FnMut(&str, f64) + Send) -> Result<Arc<OcrEngine>, String> {
    let key = dir.to_path_buf();
    if let Some(hit) = ENGINE_CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return Ok(hit);
    }
    let _guard = MODEL_LOCK.lock().await;
    if let Some(hit) = ENGINE_CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return Ok(hit);
    }
    std::fs::create_dir_all(dir).map_err(|_| "Could not make room for the text-recognition models.".to_string())?;
    let mut blobs: Vec<Vec<u8>> = Vec::new();
    for (i, spec) in MODELS.iter().enumerate() {
        let path = dir.join(spec.file);
        let existing = std::fs::read(&path).ok().filter(|b| sha256_hex(b) == spec.sha256);
        let bytes = match existing {
            Some(b) => b,
            None => {
                on(&format!("Downloading the {} ({:.1} MB, once)", spec.label, spec.mb), (i as f64) * 0.5);
                download_model(spec, &path, &mut |read, total| {
                    let f = if total > 0 { read as f64 / total as f64 } else { 0.0 };
                    on(&format!("Downloading the {} ({:.0}%)", spec.label, f * 100.0), (i as f64 + f) * 0.5);
                })
                .await?
            }
        };
        blobs.push(bytes);
    }
    on("Loading the text-recognition models", 1.0);
    let detection = rten::Model::load(blobs.remove(0)).map_err(|_| "The text-detection model could not be loaded.".to_string())?;
    let recognition = rten::Model::load(blobs.remove(0)).map_err(|_| "The text-recognition model could not be loaded.".to_string())?;
    let engine = Arc::new(
        OcrEngine::new(OcrEngineParams {
            detection_model: Some(detection),
            recognition_model: Some(recognition),
            ..Default::default()
        })
        .map_err(|_| "Text recognition could not start on this device.".to_string())?,
    );
    if let Ok(mut cache) = ENGINE_CACHE.lock() {
        if cache.len() >= 4 {
            cache.clear();
        }
        cache.insert(key, engine.clone());
    }
    Ok(engine)
}

async fn download_model<F: FnMut(u64, u64) + Send>(spec: &ModelSpec, dest: &Path, progress: &mut F) -> Result<Vec<u8>, String> {
    let resp = MODEL_HTTP
        .get(spec.url)
        .send()
        .await
        .map_err(|_| "Could not reach the model server. Check the connection and try again.".to_string())?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("The model download failed (HTTP {}). Try again later.", status.as_u16()));
    }
    let total = resp.content_length().unwrap_or(0);
    let mut data: Vec<u8> = Vec::with_capacity(total as usize);
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "The model download was interrupted. Try again.".to_string())?;
        hasher.update(&chunk);
        data.extend_from_slice(&chunk);
        progress(data.len() as u64, total);
    }
    if hex::encode(hasher.finalize()) != spec.sha256 {
        return Err("The downloaded OCR models did not match their checksum. Try again.".to_string());
    }
    let tmp = dest.with_extension("part");
    std::fs::write(&tmp, &data).map_err(|_| "Could not save the OCR models.".to_string())?;
    std::fs::rename(&tmp, dest).map_err(|_| "Could not save the OCR models.".to_string())?;
    Ok(data)
}

// ---------------------------------------------------------------- imaging

struct Prepared {
    gray: GrayImage,
    thumb: Vec<u8>,
    rotate: i32,
    skew: f32,
}

fn prepare_page(bytes: &[u8]) -> Result<Prepared, String> {
    let img = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let img = resize_max(img, WORK_MAX_SIDE);
    let thumb = cover_thumb(&img);
    let gray = img.to_luma8();
    let gray = flatten_lighting(&gray);
    let gray = stretch_contrast(&gray);
    let skew = estimate_skew(&gray);
    let gray = if skew.abs() >= 0.15 { rotate_gray(&gray, skew) } else { gray };
    let gray = resize_gray_width(&gray, OCR_MAX_WIDE);
    Ok(Prepared { gray, thumb, rotate: 0, skew })
}

fn resize_max(img: DynamicImage, max_side: u32) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w.max(h) <= max_side {
        img
    } else {
        img.resize(max_side, max_side, FilterType::Triangle)
    }
}

fn resize_gray_width(gray: &GrayImage, max_w: u32) -> GrayImage {
    let (w, h) = (gray.width(), gray.height());
    if w <= max_w || w == 0 {
        return gray.clone();
    }
    let nh = ((h as f64) * (max_w as f64) / (w as f64)).round().max(1.0) as u32;
    image::imageops::resize(gray, max_w, nh, FilterType::Triangle)
}

fn cover_thumb(img: &DynamicImage) -> Vec<u8> {
    let (w, h) = (img.width(), img.height());
    let thumb = if w > 520 && w > 0 {
        let nh = ((h as f64) * 520.0 / (w as f64)).round().max(1.0) as u32;
        img.resize_exact(520, nh, FilterType::Triangle)
    } else {
        img.clone()
    };
    let mut out = Cursor::new(Vec::new());
    let _ = thumb.write_to(&mut out, ImageFormat::Png);
    out.into_inner()
}

/// Divide out the local paper brightness so a shadowed photo reads like a flatbed scan.
/// The local white point is each block's 90th percentile, so paper lands near 255 and
/// ink keeps its density.
fn flatten_lighting(gray: &GrayImage) -> GrayImage {
    let (w, h) = (gray.width(), gray.height());
    if w == 0 || h == 0 {
        return gray.clone();
    }
    let k = (w / 36).max(8);
    let gw = (w / k) as usize;
    let gh = (h / k) as usize;
    if gw == 0 || gh == 0 {
        return gray.clone();
    }
    let mut bg = vec![255f32; gw * gh];
    let mut block: Vec<u8> = Vec::with_capacity((k * k) as usize);
    for by in 0..gh {
        for bx in 0..gw {
            block.clear();
            for yy in 0..k {
                for xx in 0..k {
                    block.push(gray.get_pixel(bx as u32 * k + xx, by as u32 * k + yy)[0]);
                }
            }
            block.sort_unstable();
            let idx = (((block.len() - 1) as f64) * 0.90).round() as usize;
            bg[by * gw + bx] = (block[idx] as f32).max(1.0);
        }
    }
    let mut out = vec![0u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let fx = (x as f32 + 0.5) / (k as f32) - 0.5;
            let fy = (y as f32 + 0.5) / (k as f32) - 0.5;
            let b = bilinear(&bg, gw, gh, fx, fy).max(1.0);
            let v = gray.get_pixel(x, y)[0] as f32;
            out[(y * w + x) as usize] = (v / b * 255.0).clamp(0.0, 255.0).round() as u8;
        }
    }
    GrayImage::from_raw(w, h, out).unwrap_or_else(|| gray.clone())
}

fn bilinear(grid: &[f32], gw: usize, gh: usize, x: f32, y: f32) -> f32 {
    let x = x.clamp(0.0, (gw.saturating_sub(1)) as f32);
    let y = y.clamp(0.0, (gh.saturating_sub(1)) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(gw - 1);
    let y1 = (y0 + 1).min(gh - 1);
    let wx = x - x0 as f32;
    let wy = y - y0 as f32;
    grid[y0 * gw + x0] * (1.0 - wx) * (1.0 - wy)
        + grid[y0 * gw + x1] * wx * (1.0 - wy)
        + grid[y1 * gw + x0] * (1.0 - wx) * wy
        + grid[y1 * gw + x1] * wx * wy
}

/// Stretch a faint page to full range; a page that already spans it is left alone.
fn stretch_contrast(gray: &GrayImage) -> GrayImage {
    let raw = gray.as_raw();
    if raw.is_empty() {
        return gray.clone();
    }
    let mut hist = [0u32; 256];
    for &p in raw {
        hist[p as usize] += 1;
    }
    let total = raw.len() as f64;
    let percentile = |q: f64| -> f32 {
        let target = (q * total).round().max(1.0) as u32;
        let mut acc = 0u32;
        for (i, &c) in hist.iter().enumerate() {
            acc += c;
            if acc >= target {
                return i as f32;
            }
        }
        255.0
    };
    let lo = percentile(0.03);
    let hi = percentile(0.97);
    if hi - lo < 8.0 || (hi >= 250.0 && lo <= 8.0) {
        return gray.clone();
    }
    let scale = 255.0 / (hi - lo);
    let out: Vec<u8> = raw.iter().map(|&p| ((p as f32 - lo) * scale).clamp(0.0, 255.0).round() as u8).collect();
    GrayImage::from_raw(gray.width(), gray.height(), out).unwrap_or_else(|| gray.clone())
}

fn small_gray(gray: &GrayImage, max_side: u32) -> (Vec<u8>, u32, u32) {
    let (w, h) = (gray.width(), gray.height());
    if w.max(h) <= max_side {
        (gray.as_raw().clone(), w, h)
    } else {
        let s = resize_max(DynamicImage::ImageLuma8(gray.clone()), max_side).to_luma8();
        (s.as_raw().clone(), s.width(), s.height())
    }
}

/// The clockwise angle that makes text rows sharpest, by projection profile.
fn estimate_skew(gray: &GrayImage) -> f32 {
    let (raw, w, h) = small_gray(gray, 600);
    if w == 0 || h == 0 {
        return 0.0;
    }
    let mask: Vec<u8> = raw.iter().map(|&p| if p < 150 { 1 } else { 0 }).collect();
    let dark = mask.iter().filter(|&&v| v == 1).count() as f64 / (w as f64 * h as f64);
    if dark > 0.9 || dark < 0.0005 {
        return 0.0;
    }
    let base = profile_score(&mask, w, h, 0.0);
    let mut best = 0.0f32;
    let mut best_score = base;
    let mut d = -6.0f32;
    while d <= 6.0 {
        let s = profile_score(&mask, w, h, d);
        if s > best_score {
            best_score = s;
            best = d;
        }
        d += 1.0;
    }
    let mut fine = best;
    let mut fine_score = profile_score(&mask, w, h, best);
    for step in 1..=10 {
        let cand = best - 1.0 + 0.2 * step as f32;
        let s = profile_score(&mask, w, h, cand);
        if s > fine_score {
            fine_score = s;
            fine = cand;
        }
    }
    if fine_score < base * 1.02 {
        0.0
    } else {
        (fine * 100.0).round() / 100.0
    }
}

fn profile_score(mask: &[u8], w: u32, h: u32, deg: f32) -> f32 {
    let (cw, ch) = (w as f32, h as f32);
    let th = deg.to_radians();
    let (s, c) = th.sin_cos();
    let cx = (cw - 1.0) / 2.0;
    let cy = (ch - 1.0) / 2.0;
    let mut sums = vec![0f32; h as usize];
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let sx = (cx + dx * c - dy * s).round();
            let sy = (cy + dx * s + dy * c).round();
            if sx >= 0.0 && sx < cw && sy >= 0.0 && sy < ch {
                sums[y as usize] += mask[(sy as u32 * w + sx as u32) as usize] as f32;
            }
        }
    }
    let n = sums.len() as f32;
    let mean = sums.iter().sum::<f32>() / n;
    sums.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n
}

fn rotate_gray(gray: &GrayImage, deg: f32) -> GrayImage {
    let (w, h) = (gray.width(), gray.height());
    let (cw, ch) = (w as f32, h as f32);
    let th = deg.to_radians();
    let (s, c) = th.sin_cos();
    let cx = (cw - 1.0) / 2.0;
    let cy = (ch - 1.0) / 2.0;
    let src = gray.as_raw();
    let mut out = vec![255u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let sx = cx + dx * c - dy * s;
            let sy = cy + dx * s + dy * c;
            if sx >= 0.0 && sx <= cw - 1.0 && sy >= 0.0 && sy <= ch - 1.0 {
                let x0 = sx.floor() as u32;
                let y0 = sy.floor() as u32;
                let x1 = (x0 + 1).min(w - 1);
                let y1 = (y0 + 1).min(h - 1);
                let wx = sx - x0 as f32;
                let wy = sy - y0 as f32;
                let p00 = src[(y0 * w + x0) as usize] as f32;
                let p01 = src[(y0 * w + x1) as usize] as f32;
                let p10 = src[(y1 * w + x0) as usize] as f32;
                let p11 = src[(y1 * w + x1) as usize] as f32;
                let v = p00 * (1.0 - wx) * (1.0 - wy) + p01 * wx * (1.0 - wy) + p10 * (1.0 - wx) * wy + p11 * wx * wy;
                out[(y * w + x) as usize] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    GrayImage::from_raw(w, h, out).unwrap_or_else(|| gray.clone())
}

// ---------------------------------------------------------------- OCR

fn ocr_lines(engine: &OcrEngine, gray: &GrayImage) -> Result<Vec<Line>, String> {
    let source = ImageSource::from_bytes(gray.as_raw(), gray.dimensions()).map_err(|_| "That page could not be prepared for reading.".to_string())?;
    let input = engine.prepare_input(source).map_err(|_| "That page could not be prepared for reading.".to_string())?;
    let words = engine.detect_words(&input).map_err(|_| "No text could be found on that page.".to_string())?;
    let line_rects = engine.find_text_lines(&input, &words);
    let texts = engine.recognize_text(&input, &line_rects).map_err(|_| "The text on that page could not be read.".to_string())?;

    let mut lines = Vec::new();
    for text_line in texts.into_iter().flatten() {
        let text = tidy(&text_line.to_string());
        if text.is_empty() || !text.chars().any(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let r = text_line.bounding_rect();
        lines.push(Line {
            text,
            x0: r.left() as f32,
            y0: r.top() as f32,
            x1: r.right() as f32,
            y1: r.bottom() as f32,
            conf: 0.0,
        });
    }
    lines.sort_by(|a, b| {
        (a.y0.round() as i64)
            .cmp(&(b.y0.round() as i64))
            .then(a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal))
    });
    Ok(lines)
}

fn mean_conf(lines: &[Line]) -> f64 {
    let confs: Vec<f64> = lines.iter().map(|l| l.conf).filter(|c| *c > 0.0).collect();
    if confs.is_empty() {
        0.0
    } else {
        confs.iter().sum::<f64>() / confs.len() as f64
    }
}

// ---------------------------------------------------------------- geometry -> paragraphs

#[derive(Debug, Clone, PartialEq)]
struct Line {
    text: String,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    conf: f64,
}

impl Line {
    fn height(&self) -> f32 {
        (self.y1 - self.y0).max(1.0)
    }
}

static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t\u{00a0}\u{2000}-\u{200b}]+").unwrap());
static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());
static PAGE_NUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(page\s*)?[\divxlcdm]{1,6}(\s*(of|/)\s*\d+)?$").unwrap());
static CAMERA_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(img|dsc|dscn|pxl|mvimg|scan|photo|image|screenshot|doc)[\s\d]*$").unwrap());
static UNDERSCORES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[_\-]+").unwrap());
static P_TRAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s+p\d+$").unwrap());
static NUM_TRAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+\d+$").unwrap());

fn tidy(text: &str) -> String {
    let collapsed = SPACES.replace_all(text, " ");
    collapsed.trim().trim_matches('|').trim().to_string()
}

fn split_columns(lines: &[Line]) -> Vec<Vec<Line>> {
    if lines.len() < 6 {
        return vec![lines.to_vec()];
    }
    let width = lines.iter().map(|l| l.x1).fold(f32::MIN, f32::max);
    if width <= 0.0 {
        return vec![lines.to_vec()];
    }
    let mut left: Vec<Line> = Vec::new();
    let mut right: Vec<Line> = Vec::new();
    let mut span: Vec<Line> = Vec::new();
    let mut strict_left = 0usize;
    let mut strict_right = 0usize;
    for l in lines {
        if l.x0 < width * 0.46 && l.x1 > width * 0.54 {
            span.push(l.clone());
        } else if (l.x0 + l.x1) * 0.5 < width * 0.5 {
            if l.x1 <= width * 0.54 {
                strict_left += 1;
            }
            left.push(l.clone());
        } else {
            if l.x0 >= width * 0.46 {
                strict_right += 1;
            }
            right.push(l.clone());
        }
    }
    if strict_left >= 3 && strict_right >= 3 && (left.len() + right.len()) as f64 >= 0.75 * lines.len() as f64 {
        let col_top = left.iter().chain(right.iter()).map(|l| l.y0).fold(f32::MAX, f32::min);
        let (top_span, bot_span): (Vec<Line>, Vec<Line>) = span.into_iter().partition(|l| l.y0 <= col_top);
        let mut out = Vec::new();
        if !top_span.is_empty() {
            out.push(top_span);
        }
        out.push(left);
        out.push(right);
        if !bot_span.is_empty() {
            out.push(bot_span);
        }
        out
    } else {
        vec![lines.to_vec()]
    }
}

/// Fold line fragments that share a baseline.
fn merge_rows(lines: &[Line]) -> Vec<Line> {
    let mut sorted: Vec<&Line> = lines.iter().collect();
    sorted.sort_by(|a, b| {
        a.y0.partial_cmp(&b.y0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut rows: Vec<Line> = Vec::new();
    for line in sorted {
        if let Some(last) = rows.last_mut() {
            let overlap = last.y1.min(line.y1) - last.y0.max(line.y0);
            if overlap > 0.45 * last.height().min(line.height()) {
                last.text = format!("{} {}", last.text, line.text).trim().to_string();
                last.x0 = last.x0.min(line.x0);
                last.y0 = last.y0.min(line.y0);
                last.x1 = last.x1.max(line.x1);
                last.y1 = last.y1.max(line.y1);
                last.conf = if last.conf > 0.0 { last.conf.min(line.conf) } else { line.conf };
                continue;
            }
        }
        rows.push(line.clone());
    }
    rows
}

fn body_height(rows: &[Line]) -> f32 {
    let mut heights: Vec<f32> = rows.iter().filter(|r| r.text.split_whitespace().count() >= 4).map(|r| r.height()).collect();
    if heights.is_empty() {
        heights = rows.iter().map(|r| r.height()).collect();
    }
    if heights.is_empty() {
        return 12.0;
    }
    heights.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    heights[heights.len() / 2].max(6.0)
}

fn is_upper_text(text: &str) -> bool {
    let mut cased = false;
    for c in text.chars() {
        if c.is_lowercase() {
            return false;
        }
        if c.is_uppercase() {
            cased = true;
        }
    }
    cased
}

fn is_heading(row: &Line, body: f32) -> bool {
    let text = row.text.trim();
    if text.is_empty() || text.chars().count() > 90 {
        return false;
    }
    let words = text.split_whitespace().count();
    if row.height() >= body * 1.28 && words <= 14 {
        return true;
    }
    if row.height() >= body * 1.08 && is_upper_text(text) && (3..=70).contains(&text.chars().count()) && words <= 10 {
        return true;
    }
    false
}

/// Join two lines of one paragraph, healing a hyphenated break.
fn join_lines(left: &str, right: &str) -> String {
    let right_lower = right.chars().next().map(|c| c.is_lowercase()).unwrap_or(false);
    if left.ends_with('-') && left.chars().count() > 1 && right_lower {
        return format!("{}{}", &left[..left.len() - 1], right);
    }
    if let Some(stripped) = left.strip_suffix('\u{00ad}') {
        return format!("{stripped}{right}");
    }
    if (left.ends_with('\u{2014}') || left.ends_with('\u{2013}') || left.ends_with('/')) && right_lower {
        return format!("{left}{right}");
    }
    format!("{left} {right}")
}

fn paragraphs_from_rows(rows: &[Line], body: f32) -> Vec<(BlockKind, String)> {
    let mut blocks: Vec<(BlockKind, String)> = Vec::new();
    if rows.is_empty() {
        return blocks;
    }
    let col_left = rows.iter().map(|r| r.x0).fold(f32::MAX, f32::min);
    let col_right = rows.iter().map(|r| r.x1).fold(f32::MIN, f32::max);
    let mut cur: Option<(BlockKind, String)> = None;
    let mut prev: Option<&Line> = None;

    for row in rows {
        let text = tidy(&row.text);
        if text.is_empty() || !text.chars().any(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        // ocrs has no confidence; 0 means "unknown" and is never treated as low.
        if row.conf > 0.0 && row.conf < 30.0 && text.chars().count() < 8 {
            continue;
        }
        if is_heading(row, body) {
            if let Some(c) = cur.take() {
                blocks.push(c);
            }
            blocks.push((BlockKind::H, text));
            prev = Some(row);
            continue;
        }
        let starts_new = match (cur.is_some(), prev) {
            (true, Some(p)) => {
                let gap = row.y0 - p.y1;
                let indent = row.x0 - col_left > body * 0.9;
                let prev_short = p.x1 < col_right - body * 1.4;
                gap > body * 0.85 || (indent && prev_short)
            }
            _ => false,
        };
        if cur.is_none() {
            cur = Some((BlockKind::P, text));
        } else if starts_new {
            if let Some(c) = cur.take() {
                blocks.push(c);
            }
            cur = Some((BlockKind::P, text));
        } else if let Some((_, buf)) = cur.as_mut() {
            *buf = join_lines(buf, &text);
        }
        prev = Some(row);
    }
    if let Some(c) = cur {
        blocks.push(c);
    }
    blocks
}

fn norm_line(text: &str) -> String {
    DIGITS.replace_all(text.trim().to_lowercase().as_str(), "#").to_string()
}

/// Drop running heads, feet and page numbers: edge lines repeated across pages.
fn drop_running(pages: &[Vec<Line>], heights: &[f32]) -> Vec<Vec<Line>> {
    use std::collections::{HashMap, HashSet};
    let mut edge: Vec<Vec<Line>> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (lines, h) in pages.iter().zip(heights.iter()) {
        let mut keep = Vec::new();
        for line in lines {
            let at_edge = line.y1 < h * 0.075 || line.y0 > h * 0.925;
            if at_edge && PAGE_NUM.is_match(&tidy(&line.text)) {
                continue;
            }
            if at_edge {
                *counts.entry(norm_line(&line.text)).or_insert(0) += 1;
            }
            keep.push(line.clone());
        }
        edge.push(keep);
    }
    let need = (((pages.len() as f64) * 0.34).round() as usize).max(2);
    let repeated: HashSet<String> = counts.into_iter().filter(|(_, c)| *c >= need).map(|(k, _)| k).collect();
    if repeated.is_empty() {
        return edge;
    }
    edge.into_iter()
        .zip(heights.iter())
        .map(|(lines, h)| {
            lines
                .into_iter()
                .filter(|l| !((l.y1 < h * 0.075 || l.y0 > h * 0.925) && repeated.contains(&norm_line(&l.text))))
                .collect()
        })
        .collect()
}

/// One page -> blocks in reading order (columns left to right).
fn page_blocks(lines: &[Line]) -> Vec<(BlockKind, String)> {
    let mut blocks = Vec::new();
    for column in split_columns(lines) {
        let rows = merge_rows(&column);
        if rows.is_empty() {
            continue;
        }
        blocks.extend(paragraphs_from_rows(&rows, body_height(&rows)));
    }
    blocks
}

// ---------------------------------------------------------------- document

struct Page {
    lines: Vec<Line>,
    height: f32,
    thumb: Vec<u8>,
    conf: f64,
    words: usize,
    chars: usize,
    rotate: i32,
    skew: f32,
}

fn build_document(pages: &[Page], title_hint: &str) -> Result<Doc, ImportError> {
    let line_sets = drop_running(
        &pages.iter().map(|p| p.lines.clone()).collect::<Vec<_>>(),
        &pages.iter().map(|p| p.height).collect::<Vec<_>>(),
    );
    let mut blocks: Vec<(BlockKind, String)> = Vec::new();
    for lines in &line_sets {
        blocks.extend(page_blocks(lines));
    }

    if !blocks.iter().any(|(k, _)| *k == BlockKind::P) {
        return Err(ImportError::new("No readable text found in those pages."));
    }

    let mut title = String::new();
    for (kind, text) in &blocks {
        if *kind == BlockKind::H && (3..=120).contains(&text.chars().count()) {
            title = text.clone();
            break;
        }
    }
    if title.is_empty() {
        title = if title_hint.trim().is_empty() { "Scanned pages".to_string() } else { title_hint.to_string() };
    }

    let mut chapters: Vec<Chapter> = Vec::new();
    let mut cur = Chapter::new(title.clone(), Vec::new());
    for (kind, text) in blocks {
        if kind == BlockKind::H && cur.blocks.iter().any(|b| b.kind != BlockKind::H) {
            chapters.push(cur);
            cur = Chapter::new(text.chars().take(90).collect::<String>(), Vec::new());
        }
        cur.blocks.push(Block::new(kind, text));
    }
    if !cur.blocks.is_empty() {
        chapters.push(cur);
    }
    if chapters.is_empty() {
        return Err(ImportError::new("No readable text found in those pages."));
    }
    if chapters[0].blocks.first().map(|b| b.kind) != Some(BlockKind::H) {
        chapters[0].title = title.clone();
        chapters[0].blocks.insert(0, Block::h(title.clone()));
    }

    let cover = pages.first().map(|p| p.thumb.clone()).unwrap_or_default();
    Ok(Doc {
        title,
        author: String::new(),
        kind: DocKind::Image,
        source: "Scan".to_string(),
        cover: Some(cover),
        cover_ext: "png".to_string(),
        chapters,
    })
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn page_report(page: &Page, n: usize) -> Value {
    json!({
        "n": n,
        "conf": round1(page.conf),
        "rotate": page.rotate,
        "skew": page.skew,
        "words": page.words,
        "chars": page.chars,
    })
}

/// A filename is a title only when it reads like one; camera names never do.
fn title_hint(saved: &[SavedPage]) -> String {
    let name = saved.first().map(|s| s.name.as_str()).unwrap_or("");
    let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let mut text = UNDERSCORES.replace_all(&stem, " ").trim().to_string();
    text = P_TRAIL.replace(&text, "").trim().to_string();
    text = NUM_TRAIL.replace(&text, "").trim().to_string();
    let fallback = format!("Scanned pages {}", today_dd_mon_yyyy());
    if text.is_empty() || CAMERA_NAME.is_match(&text) {
        return fallback;
    }
    if text.split_whitespace().count() == 1 && (text.chars().count() < 6 || text.chars().all(|c| c.is_ascii_digit())) {
        return fallback;
    }
    text.chars().take(120).collect()
}

fn today_dd_mon_yyyy() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (y, m, d) = civil_from_days((secs / 86400) as i64);
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{:02} {} {}", d, months[(m.clamp(1, 12) - 1) as usize], y)
}

/// Howard Hinnant's civil-from-days (UTC); avoids pulling in a date crate.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------- pdf of scans

/// Rasterise a PDF of scans: each page must be a JPEG image XObject (`DCTDecode`).
/// Returns the JPEG bytes in page order. Anything else keeps a clear error.
fn pdf_page_images(data: &[u8]) -> Result<Vec<Vec<u8>>, ImportError> {
    let doc = PdfDoc::load_mem(data).map_err(|_| ImportError::new("Could not open that PDF (FileDataError)."))?;
    if doc.is_encrypted() {
        return Err(ImportError::new("That PDF is password-protected."));
    }
    let pages = doc.get_pages();
    if pages.len() > MAX_PAGES {
        return Err(ImportError::new(format!("That PDF has {} pages; scans are limited to {}.", pages.len(), MAX_PAGES)));
    }
    let mut out = Vec::with_capacity(pages.len());
    for (_, page_id) in pages.iter() {
        match page_jpeg(&doc, *page_id) {
            Some(jpeg) => out.push(jpeg),
            None => {
                return Err(ImportError::new(
                    "That PDF has no text layer and its pages are not JPEG scans, so it cannot be read here.",
                ))
            }
        }
    }
    if out.is_empty() {
        return Err(ImportError::new("Those files held no pages."));
    }
    Ok(out)
}

fn page_jpeg(doc: &PdfDoc, page_id: ObjectId) -> Option<Vec<u8>> {
    let page = doc.get_dictionary(page_id).ok()?;
    let resources = resource_dict(doc, page, 0)?;
    let xobjects = resources.get(b"XObject").ok()?;
    let xobjects = match xobjects {
        Object::Reference(id) => doc.get_dictionary(*id).ok()?,
        Object::Dictionary(d) => d,
        _ => return None,
    };
    let mut best: Option<(i64, Vec<u8>)> = None;
    for (_name, value) in xobjects.iter() {
        let stream = match value {
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(Object::Stream(s)) => s,
                _ => continue,
            },
            Object::Stream(s) => s,
            _ => continue,
        };
        let is_image = stream.dict.get(b"Subtype").and_then(Object::as_name).map(|n| n == b"Image").unwrap_or(false);
        if !is_image || !filter_is_dct(&stream.dict) || stream.content.len() > MAX_PAGE_BYTES {
            continue;
        }
        let w = stream.dict.get(b"Width").and_then(Object::as_i64).unwrap_or(0);
        let h = stream.dict.get(b"Height").and_then(Object::as_i64).unwrap_or(0);
        let area = w.saturating_mul(h);
        if best.as_ref().map(|(a, _)| area > *a).unwrap_or(true) {
            best = Some((area, stream.content.clone()));
        }
    }
    best.map(|(_, bytes)| bytes)
}

/// Resources may live on the page or be inherited from a parent Pages node.
fn resource_dict<'a>(doc: &'a PdfDoc, page: &'a Dictionary, depth: usize) -> Option<&'a Dictionary> {
    if depth > 8 {
        return None;
    }
    match page.get(b"Resources") {
        Ok(Object::Dictionary(d)) => Some(d),
        Ok(Object::Reference(id)) => doc.get_dictionary(*id).ok(),
        _ => {
            let parent = page.get(b"Parent").and_then(Object::as_reference).ok()?;
            let parent = doc.get_dictionary(parent).ok()?;
            resource_dict(doc, parent, depth + 1)
        }
    }
}

fn filter_is_dct(dict: &Dictionary) -> bool {
    match dict.get(b"Filter") {
        Ok(Object::Name(name)) => name == b"DCTDecode",
        Ok(Object::Array(items)) => items.len() == 1 && items[0].as_name().map(|n| n == b"DCTDecode").unwrap_or(false),
        _ => false,
    }
}

// ---------------------------------------------------------------- tests

/// 1x1 transparent PNG: enough for the upload magic check in the route test.
#[cfg(test)]
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
    0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
    0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xfc, 0xcf, 0xc0, 0x50, 0x0f, 0x00, 0x04, 0x85, 0x01, 0x80,
    0x84, 0xa9, 0x8c, 0x21, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::AppState;
    use crate::plugins::{self, kit::{Kit, Request}};
    use serde_json::json;
    use std::collections::HashMap;

    fn kit() -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        (dir, Kit::new(state))
    }

    async fn call(kit: &Kit, method: &str, path: &str, body: Value) -> (u16, Value) {
        call_files(kit, method, path, body, vec![]).await
    }

    async fn call_files(kit: &Kit, method: &str, path: &str, body: Value, files: Vec<(String, Vec<u8>)>) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q = HashMap::new();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    fn line(text: &str, y0: f32, height: f32) -> Line {
        Line { text: text.to_string(), x0: 10.0, y0, x1: 500.0, y1: y0 + height, conf: 92.0 }
    }

    fn page(lines: Vec<Line>, height: f32, thumb: &[u8]) -> Page {
        Page { lines, height, thumb: thumb.to_vec(), conf: 90.0, words: 5, chars: 20, rotate: 0, skew: 0.0 }
    }

    // ------------------------------------------------------------ lines -> paragraphs

    #[test]
    fn hyphenated_break_is_healed() {
        let rows = vec![
            line("the quick brown fox jumps over the lazy dog and contin-", 100.0, 20.0),
            line("ues into the next line of the paragraph here", 122.0, 20.0),
        ];
        let blocks = paragraphs_from_rows(&rows, body_height(&rows));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].0, BlockKind::P);
        assert!(blocks[0].1.contains("continues into the next line"));
        assert!(!blocks[0].1.contains("- "));
    }

    #[test]
    fn a_gap_starts_a_new_paragraph() {
        let rows = vec![
            line("the quick brown fox jumps over the lazy dog", 100.0, 20.0),
            line("and carries on for a while on the same page", 122.0, 20.0),
            line("a new thought begins after a wider gap of paper", 220.0, 20.0),
        ];
        let blocks = paragraphs_from_rows(&rows, 20.0);
        assert_eq!(blocks.iter().map(|(k, _)| *k).collect::<Vec<_>>(), vec![BlockKind::P, BlockKind::P]);
        assert!(blocks[1].1.starts_with("a new thought"));
    }

    #[test]
    fn a_taller_line_becomes_a_heading() {
        let rows = vec![line("Chapter Two", 100.0, 30.0), line("the body text starts here and goes on", 140.0, 20.0)];
        let blocks = paragraphs_from_rows(&rows, 20.0);
        assert_eq!(blocks[0], (BlockKind::H, "Chapter Two".to_string()));
        assert_eq!(blocks[1].0, BlockKind::P);
    }

    #[test]
    fn paragraph_text_is_tidied() {
        let rows = vec![line("  spaced   out\u{00a0}words |", 100.0, 20.0)];
        let blocks = paragraphs_from_rows(&rows, 20.0);
        assert_eq!(blocks[0].1, "spaced out words");
    }

    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(25))]
        #[test]
        fn join_lines_never_loses_a_word(y0s in prop::collection::vec(0f32..1000.0, 0..6)) {
            let mut ys = y0s;
            ys.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let rows: Vec<Line> = ys
                .iter()
                .enumerate()
                .map(|(i, &y)| line(&format!("words on line number {i} of this paragraph"), y, 20.0))
                .collect();
            let blocks = paragraphs_from_rows(&rows, 20.0);
            let joined = blocks.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join(" ");
            for i in 0..rows.len() {
                prop_assert!(joined.contains(&format!("number {i}")), "lost line {i} in {joined:?}");
            }
        }
    }

    // ------------------------------------------------------------ running heads

    #[test]
    fn running_head_and_page_numbers_are_dropped_across_pages() {
        let mut pages = Vec::new();
        for n in 1..=3 {
            pages.push(vec![
                line("The Keeper's Log", 5.0, 18.0),
                line(&format!("body text of page {n} that should survive intact"), 400.0, 20.0),
                line(&n.to_string(), 980.0, 14.0),
            ]);
        }
        let out = drop_running(&pages, &[1000.0, 1000.0, 1000.0]);
        for (page, n) in out.iter().zip(1..=3) {
            let texts: Vec<&str> = page.iter().map(|l| l.text.as_str()).collect();
            assert!(!texts.contains(&"The Keeper's Log"));
            assert!(!texts.contains(&n.to_string().as_str()));
            assert!(texts.iter().any(|t| t.contains("should survive")));
        }
    }

    #[test]
    fn an_edge_line_seen_once_is_kept() {
        let pages = vec![
            vec![line("The Keeper's Log", 5.0, 18.0), line("body of one here now", 400.0, 20.0)],
            vec![
                line("The Keeper's Log", 5.0, 18.0),
                line("body of two here now", 400.0, 20.0),
                line("a one-off note", 30.0, 14.0),
            ],
            vec![line("The Keeper's Log", 5.0, 18.0), line("body of three here now", 400.0, 20.0)],
        ];
        let out = drop_running(&pages, &[1000.0, 1000.0, 1000.0]);
        assert!(out[1].iter().any(|l| l.text == "a one-off note"));
    }

    // ------------------------------------------------------------ document assembly

    #[test]
    fn pages_keep_their_order_and_the_first_page_is_the_cover() {
        let p1 = page(
            vec![line("First Chapter", 100.0, 30.0), line("alpha beta gamma delta epsilon", 150.0, 20.0)],
            1000.0,
            b"one",
        );
        let p2 = page(vec![line("zulu yankee xray whiskey victor", 150.0, 20.0)], 1000.0, b"two");
        let doc = build_document(&[p1, p2], "").unwrap();
        let text = doc
            .chapters
            .iter()
            .flat_map(|c| c.blocks.iter())
            .map(|b| b.text.clone())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.find("alpha").unwrap() < text.find("zulu").unwrap());
        assert_eq!(doc.title, "First Chapter");
        assert_eq!(doc.cover.as_deref(), Some(b"one".as_slice()));
        assert_eq!(doc.cover_ext, "png");
        assert_eq!(doc.kind, DocKind::Image);
    }

    #[test]
    fn a_page_without_text_raises() {
        assert!(build_document(&[page(vec![], 1000.0, b"")], "").is_err());
    }

    #[test]
    fn title_hint_prefers_a_real_name_over_a_camera_file() {
        let hint = |name: &str| {
            title_hint(&[SavedPage { path: PathBuf::from("001.png"), name: name.to_string() }])
        };
        assert!(hint("keeper-scans p1").starts_with("keeper scans"));
        assert_eq!(hint("The Keeper's Log 2.png"), "The Keeper's Log");
        for camera in ["IMG_2043.png", "PXL_20231210_101500.jpg", "scan 0042.png", "live1.png"] {
            assert!(hint(camera).starts_with("Scanned pages"), "{camera}");
        }
    }

    // ------------------------------------------------------------ the route

    async fn wait_job(kit: &Kit, id: &str) -> crate::store::JobRow {
        for _ in 0..600 {
            if let Ok(Some(j)) = kit.store().job(id) {
                if j.status == "done" || j.status == "error" {
                    return j;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the scan job never finished");
    }

    #[tokio::test]
    async fn scan_upload_builds_one_document_in_page_order_through_the_router() {
        let (_dir, kit) = kit();
        let (status, body) = call_files(
            &kit,
            "POST",
            "scan",
            json!({ "fake": true }),
            vec![
                ("first.png".to_string(), TINY_PNG.to_vec()),
                ("second.png".to_string(), TINY_PNG.to_vec()),
            ],
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["pages"], 2);
        let job = wait_job(&kit, body["job"].as_str().unwrap()).await;
        assert_eq!(job.status, "done", "{}", job.detail);
        let doc_id = job.result;
        let (meta, doc) = kit.doc(&doc_id).expect("saved document");
        let text = doc.paras.iter().map(|p| p.text.clone()).collect::<Vec<_>>().join(" ");
        assert!(text.find("page 001").unwrap() < text.find("page 002").unwrap(), "{text}");
        assert_eq!(meta["kind"], "image");
        let pages = meta["extra"]["scan"]["pages"].as_array().unwrap();
        assert_eq!(pages.iter().map(|p| p["n"].as_i64().unwrap()).collect::<Vec<_>>(), vec![1, 2]);
        assert!(pages.iter().all(|p| p["conf"].as_f64().unwrap() == 90.0));
    }

    #[tokio::test]
    async fn scan_refuses_a_file_that_is_not_a_page() {
        let (_dir, kit) = kit();
        let (status, body) = call_files(
            &kit,
            "POST",
            "scan",
            json!(null),
            vec![("notes.txt".to_string(), b"hello there".to_vec())],
        )
        .await;
        assert_eq!(status, 422);
        assert!(body["detail"].as_str().unwrap().contains("not a page image"));
    }

    #[tokio::test]
    async fn scan_needs_at_least_one_page() {
        let (_dir, kit) = kit();
        assert_eq!(call(&kit, "POST", "scan", json!(null)).await.0, 400);
    }

    #[tokio::test]
    async fn langs_reports_the_bundled_language() {
        let (_dir, kit) = kit();
        let (status, body) = call(&kit, "GET", "scan/langs", json!(null)).await;
        assert_eq!(status, 200);
        assert!(body["langs"].as_array().unwrap().iter().any(|l| l == "eng"));
        assert_eq!(body["only_eng"], true);
        assert_eq!(body["download_mb"], 12);
    }

    #[test]
    fn a_jpeg_scan_pdf_yields_its_page_image() {
        let data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/scan_page.pdf")).unwrap();
        let pages = pdf_page_images(&data).expect("a JPEG scan PDF should yield its page");
        assert_eq!(pages.len(), 1);
        assert!(pages[0].starts_with(&[0xff, 0xd8, 0xff]), "the page is not a JPEG");
        let img = image::load_from_memory(&pages[0]).expect("the extracted page should decode");
        assert_eq!((img.width(), img.height()), (1500, 420));
    }

    // ------------------------------------------------------------ live OCR (ignored)

    fn tokens(text: &str) -> Vec<String> {
        text.split_whitespace()
            .map(|w| w.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase())
            .filter(|w| !w.is_empty())
            .collect()
    }

    fn lcs_len(a: &[String], b: &[String]) -> usize {
        let mut prev = vec![0usize; b.len() + 1];
        for x in a {
            let mut cur = vec![0usize; b.len() + 1];
            for (j, y) in b.iter().enumerate() {
                cur[j + 1] = if x == y { prev[j] + 1 } else { prev[j + 1].max(cur[j]) };
            }
            prev = cur;
        }
        prev[b.len()]
    }

    /// Downloads the real models and reads a rendered page. Run in release:
    /// `cargo test --release live_ocr_accuracy -- --ignored --nocapture`
    #[ignore]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_ocr_accuracy_reads_rendered_text() {
        let dir = tempfile::TempDir::new().unwrap();
        let models = std::env::var("LORELEI_SCAN_MODELS").map(PathBuf::from).unwrap_or_else(|_| dir.path().join("models"));
        let started = Instant::now();
        let engine = load_engine(&models, |_, _| {}).await.expect("models should load");
        let model_time = started.elapsed();

        let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/scan_text.png")).unwrap();
        let prepared = prepare_page(&bytes).expect("fixture should decode");
        let lines = ocr_lines(&engine, &prepared.gray).expect("ocr should run");
        let got = lines.iter().map(|l| l.text.clone()).collect::<Vec<_>>().join(" ");

        let expected = "the keeper of the lighthouse watched the grey sea every morning he climbed the narrow stairs and lit the lamp before the ships came home";
        let want = tokens(expected);
        let have = tokens(&got);
        let matched = lcs_len(&want, &have);
        let accuracy = 100.0 * matched as f64 / want.len() as f64;

        println!("models ready in {:.1}s", model_time.as_secs_f64());
        println!("OCR text: {got}");
        println!("word accuracy: {accuracy:.1}% ({matched}/{})", want.len());
        assert!(accuracy >= 80.0, "word accuracy {accuracy:.1}%");
    }
}
