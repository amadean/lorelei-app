//! Project Gutenberg Discover: the port of `server.py`'s `/api/discover` and
//! `/api/discover/add` (the OPDS search catalogue and the EPUB3 download).
//!
//! The catalogue is keyless and answers in about a second. Results are cached for
//! an hour per query+page, exactly like the Python server. `add` returns a [`Doc`];
//! skipping a book that is already in the library is the store's job (it compares
//! `Doc::source`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::epub::from_epub;
use super::model::{Doc, ImportError, ImportResult};
use super::web::BOT_UA;

/// One catalogue row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverItem {
    pub gid: u64,
    pub title: String,
    pub author: String,
    pub cover: String,
}

/// One page of catalogue rows plus whether another page exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverPage {
    pub items: Vec<DiscoverItem>,
    pub next: bool,
}

static CACHE: LazyLock<Mutex<HashMap<String, (Instant, DiscoverPage)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static ENTRY_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/ebooks/(\d+)\.opds$").unwrap());

/// Page size the Gutenberg OPDS search uses.
pub const PAGE_SIZE: u32 = 25;

pub fn gutenberg_url(gid: u64) -> String {
    format!("https://www.gutenberg.org/ebooks/{gid}")
}

pub fn epub_url(gid: u64) -> String {
    format!("https://www.gutenberg.org/ebooks/{gid}.epub3.images")
}

pub fn cover_url(gid: u64) -> String {
    format!("https://www.gutenberg.org/cache/epub/{gid}/pg{gid}.cover.medium.jpg")
}

fn attr(e: &quick_xml::events::BytesStart<'_>, name: &str) -> Option<String> {
    for a in e.attributes().flatten() {
        if a.key.local_name().as_ref() == name.as_bytes() {
            return a.unescape_value().ok().map(|v| v.into_owned());
        }
    }
    None
}

fn text_of(t: &quick_xml::events::BytesText<'_>) -> String {
    match t.decode() {
        Ok(cow) => quick_xml::escape::unescape(&cow).map(|c| c.into_owned()).unwrap_or_else(|_| cow.into_owned()),
        Err(_) => String::new(),
    }
}

/// Parse one OPDS search page (Atom entries with `/ebooks/<id>.opds` ids).
pub fn parse_opds(xml: &str) -> DiscoverPage {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut items = Vec::new();
    let mut next = false;
    let mut entry: Option<(String, String, String)> = None; // id, title, content
    let mut field: Option<&'static str> = None;
    let mut buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name().local_name();
                match name.as_ref() {
                    b"entry" => entry = Some((String::new(), String::new(), String::new())),
                    b"id" => {
                        field = Some("id");
                        buf.clear();
                    }
                    b"title" if entry.is_some() => {
                        field = Some("title");
                        buf.clear();
                    }
                    b"content" if entry.is_some() => {
                        field = Some("content");
                        buf.clear();
                    }
                    b"link" => {
                        if attr(&e, "rel").as_deref() == Some("next") {
                            next = true;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if field.is_some() {
                    buf.push_str(&text_of(&t));
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name().local_name();
                if name.as_ref() == b"entry" {
                    if let Some((id, title, content)) = entry.take() {
                        if let Some(caps) = ENTRY_ID.captures(id.trim()) {
                            if let Ok(gid) = caps[1].parse::<u64>() {
                                items.push(DiscoverItem {
                                    gid,
                                    title: title.trim().to_string(),
                                    author: content.trim().to_string(),
                                    cover: cover_url(gid),
                                });
                            }
                        }
                    }
                } else if field.is_some() {
                    let key = field.take().unwrap();
                    let value = buf.trim().to_string();
                    if let Some(slot) = entry.as_mut() {
                        match key {
                            "id" => slot.0 = value,
                            "title" => slot.1 = value,
                            "content" => slot.2 = value,
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    DiscoverPage { items, next }
}

/// Search the public-domain shelf. `q` empty means "most downloaded".
pub async fn discover(q: &str, page: u32) -> ImportResult<DiscoverPage> {
    let q = q.trim();
    let page = page.max(1);
    let key = format!("{q}|{page}");
    if let Some((at, cached)) = CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        if at.elapsed() < Duration::from_secs(3600) {
            return Ok(cached);
        }
    }

    let mut request = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| ImportError::new(format!("The book catalogue is not answering ({}).", e)))?
        .get("https://www.gutenberg.org/ebooks/search.opds/")
        .header(reqwest::header::USER_AGENT, BOT_UA)
        .query(&[("start_index", (1 + PAGE_SIZE * (page - 1)).to_string())]);
    if q.is_empty() {
        request = request.query(&[("sort_order", "downloads".to_string())]);
    } else {
        let q: String = q.chars().take(80).collect();
        request = request.query(&[("query", q)]);
    }
    let response = request
        .send()
        .await
        .map_err(|e| ImportError::new(format!("The book catalogue is not answering ({}).", e.without_url())))?;
    if response.status().as_u16() >= 400 {
        return Err(ImportError::new(format!("The book catalogue is not answering (HTTP {}).", response.status().as_u16())));
    }
    let body = response
        .text()
        .await
        .map_err(|e| ImportError::new(format!("The book catalogue is not answering ({}).", e.without_url())))?;
    let out = parse_opds(&body);
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(key, (Instant::now(), out.clone()));
    }
    Ok(out)
}

/// Download one Gutenberg book and import it as an EPUB.
pub async fn add(gid: u64) -> ImportResult<Doc> {
    let url = epub_url(gid);
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| ImportError::new(format!("Project Gutenberg is not answering ({}).", e)))?
        .get(&url)
        .header(reqwest::header::USER_AGENT, BOT_UA)
        .send()
        .await
        .map_err(|e| ImportError::new(format!("Project Gutenberg is not answering ({}).", e.without_url())))?;
    if response.status().as_u16() != 200 {
        return Err(ImportError::new(format!("Project Gutenberg answered HTTP {}.", response.status().as_u16())));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| ImportError::new(format!("Project Gutenberg is not answering ({}).", e.without_url())))?;
    let mut doc = from_epub(&bytes, &format!("pg{gid}.epub"))?;
    doc.source = gutenberg_url(gid);
    Ok(doc)
}
