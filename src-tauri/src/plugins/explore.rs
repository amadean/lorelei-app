//! Explore: the free catalogue (Gutenberg shelves, Standard Ebooks, LibriVox audiobooks),
//! "More like this", and the audiobook player.
//!
//! Port of `ref-python/features/explore.py`. The same three keyless catalogues feed one page.
//! Two things differ from the web version, both because the app's web view is not a server:
//!
//! * Covers are returned as the catalogues' own https URLs (the page CSP allows those hosts)
//!   instead of being proxied through `/cover`.
//! * Audiobook chapters are the direct archive.org MP3 URLs. The web view plays remote https
//!   audio, so the player uses `sections[n].url`; `/audiobook/<doc>/<n>/audio` still answers
//!   with the URL for callers that ask for it.
//!
//! Responses are cached for an hour in memory and mirrored to disk so a restart paints the
//! page instantly. The only persistent state is a resume position per audiobook (`kit.kv`).

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use crate::import::{self, clean, Block, Chapter, Doc, DocKind};
use crate::segment;
use crate::store::{new_id, DocMeta};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::Url;

pub fn plugin() -> Plugin {
    Plugin { name: "explore", title: "Explore", web: true, css: true, schema: "", handle }
}

const GB: &str = "https://www.gutenberg.org";
const SE: &str = "https://standardebooks.org";
const LV: &str = "https://librivox.org/api/feed/audiobooks/";
const IA: &str = "https://archive.org";
const TTL: Duration = Duration::from_secs(3600);
const SHELF_ITEMS: usize = 24;

/// Genre shelves. Gutenberg's bookshelves are the reliable genre index; Romance is a
/// downloads-sorted search because its shelves are nearly empty.
const GENRES: &[(&str, &str, &[u32], &[&str])] = &[
    ("science-fiction", "Science fiction", &[68], &[]),
    ("detective", "Detective", &[30, 51], &[]),
    ("romance", "Romance", &[], &["romance"]),
    ("philosophy", "Philosophy", &[57], &[]),
    ("children", "Children", &[20], &[]),
    ("poetry", "Poetry", &[60], &[]),
    ("history", "History", &[141, 142], &[]),
    ("adventure", "Adventure", &[82], &[]),
];

// ---------------------------------------------------------------- http

/// Every catalogue read goes through this, so the parsers and shelf builder can be tested
/// on saved fixtures without touching the network.
pub trait Fetcher: Send + Sync {
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>>;
}

pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new(timeout: u64) -> Http {
        Http {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(timeout))
                .connect_timeout(Duration::from_secs(8))
                .redirect(crate::import::net::safe_redirect_policy())
                .build()
                .expect("http client"),
        }
    }
}

impl Fetcher for Http {
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        let client = self.client.clone();
        let url = url.to_string();
        Box::pin(async move {
            let parsed = crate::import::net::check_url(&url)?;
            crate::import::net::check_url_dns(&parsed).await?;
            let response = client
                .get(&url)
                .header(reqwest::header::USER_AGENT, crate::import::web::BOT_UA)
                .send()
                .await
                .map_err(|e| format!("{} did not answer ({}).", host_of(&url), e.without_url()))?;
            let status = response.status().as_u16();
            if status != 200 {
                return Err(format!("{} answered HTTP {}.", host_of(&url), status));
            }
            crate::import::net::read_bytes_limited(response, crate::import::net::MAX_BOOK_BYTES).await
        })
    }
}

static HTTP: LazyLock<Http> = LazyLock::new(|| Http::new(30));

fn host_of(url: &str) -> String {
    Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.to_string())
}

// ---------------------------------------------------------------- cache

static CACHE: LazyLock<Mutex<HashMap<String, (Instant, Value)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached(key: &str) -> Option<Value> {
    let map = CACHE.lock().ok()?;
    let (at, value) = map.get(key)?;
    (at.elapsed() < TTL).then(|| value.clone())
}

fn cache_put(key: &str, value: Value) {
    if let Ok(mut map) = CACHE.lock() {
        if map.len() >= 128 {
            map.retain(|_, (at, _)| at.elapsed() < TTL);
            if map.len() >= 128 {
                if let Some(oldest) = map.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                }
            }
        }
        map.insert(key.to_string(), (Instant::now(), value));
    }
}

#[cfg(test)]
fn cache_clear() {
    if let Ok(mut map) = CACHE.lock() {
        map.clear();
    }
}

fn cache_file(kit: &Kit) -> std::path::PathBuf {
    kit.feature_dir("explore").join("home.json")
}

fn disk_home(kit: &Kit) -> Option<(f64, Value)> {
    let raw = std::fs::read_to_string(cache_file(kit)).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let at = parsed.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let data = parsed.get("data")?.clone();
    Some((at, data))
}

fn store_home(kit: &Kit, value: &Value) {
    let raw = json!({ "at": crate::store::now(), "data": value });
    let path = cache_file(kit);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, raw.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

// ---------------------------------------------------------------- parsers

#[derive(Debug, Default, Clone)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<Node>,
}

impl Node {
    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }
    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |c| c.name == name)
    }
    fn attr(&self, name: &str) -> String {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default()
    }
    fn all_text(&self) -> String {
        let mut out = self.text.clone();
        for c in &self.children {
            out.push_str(&c.all_text());
        }
        out
    }
    fn text_clean(&self) -> String {
        clean(&self.all_text())
    }
}

fn xml_text(t: &quick_xml::events::BytesText<'_>) -> String {
    match t.decode() {
        Ok(cow) => quick_xml::escape::unescape(&cow).map(|c| c.into_owned()).unwrap_or_else(|_| cow.into_owned()),
        Err(_) => String::new(),
    }
}

fn node_name(e: &quick_xml::events::BytesStart<'_>) -> String {
    String::from_utf8_lossy(e.name().local_name().as_ref()).to_string()
}

fn node_attrs(e: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    e.attributes()
        .flatten()
        .map(|a| {
            let key = String::from_utf8_lossy(a.key.local_name().as_ref()).to_string();
            let val = a.unescape_value().map(|v| v.into_owned()).unwrap_or_default();
            (key, val)
        })
        .collect()
}

fn parse_xml(raw: &[u8]) -> Result<Node, String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(raw);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<Node> = Vec::new();
    let mut root: Option<Node> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => stack.push(Node { name: node_name(&e), attrs: node_attrs(&e), text: String::new(), children: Vec::new() }),
            Ok(Event::Empty(e)) => {
                let node = Node { name: node_name(&e), attrs: node_attrs(&e), text: String::new(), children: Vec::new() };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::Text(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&xml_text(&t));
                }
            }
            Ok(Event::CData(c)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&String::from_utf8_lossy(&c));
                }
            }
            Ok(Event::End(_)) => {
                if let Some(node) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        root = Some(node);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("That catalogue sent XML that could not be read ({e}).")),
            _ => {}
        }
    }
    root.ok_or_else(|| "That catalogue sent an empty document.".to_string())
}

static EBOOK_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/ebooks/(\d+)(?:\.opds)?$").unwrap());
static DOWNLOADS_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\d,]+ downloads$").unwrap());

/// Books from a Gutenberg OPDS feed. Navigation entries (sort by, subjects) are skipped.
pub fn parse_gutenberg_opds(raw: &[u8]) -> Vec<Value> {
    let Ok(root) = parse_xml(raw) else { return Vec::new() };
    let mut out = Vec::new();
    for e in root.children_named("entry") {
        let ident = e.child("id").map(|n| n.all_text().trim().to_string()).unwrap_or_default();
        let Some(caps) = EBOOK_ID.captures(&ident) else { continue };
        let Ok(gid) = caps[1].parse::<u64>() else { continue };
        let mut author = e.child("content").map(|n| n.text_clean()).unwrap_or_default();
        if DOWNLOADS_ONLY.is_match(&author) {
            author.clear();
        }
        out.push(json!({
            "source": "gutenberg",
            "id": gid.to_string(),
            "gid": gid,
            "title": e.child("title").map(|n| n.text_clean()).unwrap_or_default(),
            "author": author,
            "cover": format!("{GB}/cache/epub/{gid}/pg{gid}.cover.medium.jpg"),
        }));
    }
    out
}

/// Standard Ebooks new releases: title, author, cover and the EPUB enclosure link.
pub fn parse_standard_atom(raw: &[u8]) -> Vec<Value> {
    let Ok(root) = parse_xml(raw) else { return Vec::new() };
    let mut out = Vec::new();
    for e in root.children_named("entry") {
        let ident = e.child("id").map(|n| n.all_text().trim().to_string()).unwrap_or_default();
        let path = Url::parse(&ident).ok().map(|u| u.path().trim_end_matches('/').to_string()).unwrap_or_default();
        if !path.starts_with("/ebooks/") {
            continue;
        }
        let mut epub = String::new();
        for link in e.children_named("link") {
            if link.attr("rel") == "enclosure" && link.attr("type").contains("epub") {
                epub = link.attr("href");
                break;
            }
        }
        let thumb = e.child("thumbnail").map(|n| n.attr("url")).unwrap_or_default();
        let subjects: Vec<String> = e.children_named("category").map(|c| c.attr("term")).filter(|t| !t.is_empty()).collect();
        let note: String = clean(&e.child("summary").map(|n| n.all_text()).unwrap_or_default()).chars().take(220).collect();
        out.push(json!({
            "source": "standard",
            "id": path,
            "title": e.child("title").map(|n| n.text_clean()).unwrap_or_default(),
            "author": e.child("author").and_then(|a| a.child("name")).map(|n| n.text_clean()).unwrap_or_default(),
            "cover": thumb,
            "epub": if epub.is_empty() { se_epub(&path) } else { epub },
            "subjects": subjects,
            "note": note,
        }));
    }
    out
}

static SE_BOOK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<li[^>]*typeof="schema:Book"[^>]*about="(/ebooks/[^"]+)"(.*?)</li>"#).unwrap());
static SE_TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)<span property="schema:name">(.*?)</span>"#).unwrap());
static SE_AUTHOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)class="author".*?<span property="schema:name">(.*?)</span>"#).unwrap());
static SE_COVER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<img src="([^"]*cover@2x\.jpg)""#).unwrap());
static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());

fn untag(text: &str) -> String {
    clean(&TAGS.replace_all(text, " "))
}

/// Standard Ebooks' search page is schema.org markup; pull book, author, cover, epub.
pub fn parse_standard_search(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for m in SE_BOOK.captures_iter(text) {
        let path = m[1].trim_end_matches('/').to_string();
        let block = &m[2];
        let title = SE_TITLE.captures(block).map(|c| untag(&c[1])).filter(|t| !t.is_empty());
        let author = SE_AUTHOR.captures(block).map(|c| untag(&c[1])).unwrap_or_default();
        let cover = SE_COVER.captures(block).map(|c| {
            if c[1].starts_with('/') {
                format!("{SE}{}", &c[1])
            } else {
                c[1].to_string()
            }
        }).unwrap_or_default();
        let fallback = path.rsplit('/').next().unwrap_or("").to_string();
        out.push(json!({
            "source": "standard",
            "id": path,
            "title": title.unwrap_or(fallback),
            "author": author,
            "cover": cover,
            "epub": se_epub(&path),
            "subjects": [],
        }));
    }
    out
}

/// Standard Ebooks download url from a book path (`/ebooks/author/book`).
pub fn se_epub(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    let inner = trimmed.strip_prefix("ebooks/").unwrap_or(trimmed);
    let slug = inner.replace('/', "_");
    format!("{SE}/ebooks/{inner}/downloads/{slug}.epub?source=explore")
}

/// Chapters of a LibriVox book: title, mp3 url, seconds, readers.
pub fn parse_librivox_sections(book: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(sections) = book.get("sections").and_then(|s| s.as_array()) else { return out };
    for (i, s) in sections.iter().enumerate() {
        let url = s.get("listen_url").and_then(|v| v.as_str()).unwrap_or("").trim();
        if url.is_empty() {
            continue;
        }
        let title = clean(s.get("title").and_then(|v| v.as_str()).unwrap_or(&format!("Section {}", i + 1)));
        let readers: Vec<String> = s
            .get("readers")
            .and_then(|r| r.as_array())
            .map(|rs| rs.iter().filter_map(|r| r.get("display_name").and_then(|v| v.as_str()).map(str::to_string)).collect())
            .unwrap_or_default();
        out.push(json!({
            "title": title,
            "url": url,
            "duration": seconds(s.get("playtime")),
            "readers": readers,
        }));
    }
    out
}

/// Chapters from an archive.org item. Track-numbered mp3s only (the 64 kb copies carry no track).
pub fn parse_archive_sections(meta: &Value, identifier: &str) -> Vec<Value> {
    let mut rows: Vec<(i64, Value)> = Vec::new();
    let Some(files) = meta.get("files").and_then(|f| f.as_array()) else { return Vec::new() };
    for f in files {
        let name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if !name.to_lowercase().ends_with(".mp3") {
            continue;
        }
        let Some(track) = f.get("track").filter(|t| !t.is_null()) else { continue };
        let track_text = match track {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        let Ok(track) = track_text.split('/').next().unwrap_or("").trim().parse::<i64>() else { continue };
        let fallback = name.rsplit('/').next().unwrap_or(name);
        rows.push((
            track,
            json!({
                "title": clean(f.get("title").and_then(|v| v.as_str()).unwrap_or(fallback)),
                "url": format!("{IA}/download/{}/{}", quote_component(identifier), quote_path(name)),
                "duration": seconds(f.get("length")),
                "readers": [],
            }),
        ));
    }
    rows.sort_by_key(|r| r.0);
    rows.into_iter().map(|r| r.1).collect()
}

/// The popular LibriVox shelf: archive.org's most-downloaded librivoxaudio items.
pub fn parse_archive_search(data: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(docs) = data.pointer("/response/docs").and_then(|d| d.as_array()) else { return out };
    for d in docs {
        let ident = d.get("identifier").and_then(|v| v.as_str()).unwrap_or("").trim();
        if ident.is_empty() {
            continue;
        }
        let creator = match d.get("creator") {
            Some(Value::Array(a)) => a.first().and_then(|v| v.as_str()).unwrap_or(""),
            Some(Value::String(s)) => s.as_str(),
            _ => "",
        };
        out.push(json!({
            "source": "librivox",
            "id": ident,
            "title": clean(d.get("title").and_then(|v| v.as_str()).unwrap_or(ident)),
            "author": clean(creator),
            "cover": format!("{IA}/services/img/{}", quote_component(ident)),
            "downloads": d.get("downloads").cloned().unwrap_or(Value::Null),
        }));
    }
    out
}

/// A Gutenberg book record links its author, subject and bookshelf indexes: the real "like this".
pub fn parse_gutenberg_related(raw: &[u8]) -> Vec<String> {
    let Ok(root) = parse_xml(raw) else { return Vec::new() };
    let mut links: Vec<String> = Vec::new();
    for scope in std::iter::once(&root).chain(root.children_named("entry")) {
        for link in scope.children_named("link") {
            if link.attr("rel") == "related" {
                links.push(link.attr("href"));
            }
        }
    }
    let author: Vec<&String> = links.iter().filter(|h| h.contains("/ebooks/author/")).collect();
    let subjects: Vec<&String> = links.iter().filter(|h| h.contains("/ebooks/subject/")).collect();
    let shelves: Vec<&String> = links.iter().filter(|h| h.contains("/ebooks/bookshelf/")).collect();
    let mut out: Vec<String> = Vec::new();
    out.extend(author.into_iter().take(1).cloned());
    out.extend(subjects.into_iter().take(2).cloned());
    out.extend(shelves.into_iter().take(1).cloned());
    out.truncate(4);
    out
}

pub fn parse_gutenberg_subjects(raw: &[u8]) -> Vec<String> {
    let Ok(root) = parse_xml(raw) else { return Vec::new() };
    let mut terms: Vec<String> = Vec::new();
    for scope in std::iter::once(&root).chain(root.children_named("entry")) {
        for c in scope.children_named("category") {
            if c.attr("scheme").ends_with("LCSH") {
                let term = c.attr("term");
                if !term.is_empty() {
                    terms.push(term);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    terms.into_iter().filter(|t| seen.insert(t.clone())).take(6).collect()
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Seconds from a number or an `h:mm:ss` / `mm:ss` string.
pub fn seconds(value: Option<&Value>) -> f64 {
    static PLAIN_NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+(\.\d+)?$").unwrap());
    let Some(value) = value else { return 0.0 };
    match value {
        Value::Number(n) => round1(n.as_f64().unwrap_or(0.0)),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return 0.0;
            }
            if PLAIN_NUM.is_match(text) {
                return round1(text.parse().unwrap_or(0.0));
            }
            let mut total = 0.0;
            for part in text.split(':') {
                let Ok(n) = part.parse::<f64>() else { return 0.0 };
                total = total * 60.0 + n;
            }
            round1(total)
        }
        _ => 0.0,
    }
}

/// An author name as a search phrase: honorifics and life dates removed.
pub fn author_key(author: &str) -> String {
    static LIFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\((?:ca\.?\s*)?\d{4}[^)]*\)").unwrap());
    static HONORIFIC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:sir|dame|dr|mr|mrs|ms|miss|rev|prof)\.?\s+").unwrap());
    static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    let text = LIFE.replace_all(author, "");
    let text = HONORIFIC.replace(text.trim(), "");
    let text = SPACES.replace_all(&text, " ");
    text.trim_matches(|c: char| c == ',' || c == ';' || c.is_whitespace()).chars().take(80).collect()
}

/// One row per catalogue id, keeping the first (best) occurrence.
pub fn dedupe_items(items: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for it in items {
        let key = (
            it.get("source").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            it.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        );
        if seen.insert(key) {
            out.push(it);
        }
    }
    out
}

fn norm_title(text: &str) -> String {
    static NON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());
    static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    let lower = text.to_lowercase();
    SPACES.replace_all(NON.replace_all(&lower, " ").trim(), " ").trim().to_string()
}

/// Round-robin across feeds so one author index cannot swamp the shelf; one row per work.
pub fn mix_lists(lists: &[Vec<Value>], limit: usize, drop_gid: u64, drop_title: &str) -> Vec<Value> {
    let own = norm_title(drop_title);
    let mut seen_work = HashSet::new();
    let mut seen_title = HashSet::new();
    let mut out = Vec::new();
    let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
    for row in 0..longest {
        for list in lists {
            let Some(it) = list.get(row) else { continue };
            let gid = it.get("gid").and_then(|v| v.as_u64()).unwrap_or(0);
            if gid == drop_gid {
                continue;
            }
            let title = norm_title(it.get("title").and_then(|v| v.as_str()).unwrap_or(""));
            let author = it.get("author").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            let work = format!("{title}|{author}");
            if title.is_empty() || seen_work.contains(&work) || seen_title.contains(&title) || (!own.is_empty() && title == own) {
                continue;
            }
            seen_work.insert(work);
            seen_title.insert(title);
            out.push(it.clone());
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}

// ---------------------------------------------------------------- urls

fn url_with(base: &str, params: &[(&str, &str)]) -> String {
    let mut url = Url::parse(base).expect("catalogue url");
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in params {
            q.append_pair(k, v);
        }
    }
    url.to_string()
}

fn quote_component(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn quote_path(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------- shelves

async fn gb_shelf(f: &dyn Fetcher, shelf: Option<u32>, query: Option<&str>, sort: bool, limit: usize) -> Result<Vec<Value>, String> {
    let url = match shelf {
        Some(id) => format!("{GB}/ebooks/bookshelf/{id}.opds"),
        None => {
            let mut params: Vec<(&str, &str)> = Vec::new();
            if let Some(q) = query.filter(|q| !q.is_empty()) {
                params.push(("query", q));
            }
            if sort {
                params.push(("sort_order", "downloads"));
            }
            url_with(&format!("{GB}/ebooks/search.opds/"), &params)
        }
    };
    let body = f.get(&url).await?;
    let mut items = dedupe_items(parse_gutenberg_opds(&body));
    items.truncate(limit);
    Ok(items)
}

async fn gb_genre(f: &dyn Fetcher, genre: &(&str, &str, &[u32], &[&str])) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    for sid in genre.2 {
        if let Ok(mut got) = gb_shelf(f, Some(*sid), None, false, SHELF_ITEMS).await {
            items.append(&mut got);
        }
        if dedupe_items(items.clone()).len() >= SHELF_ITEMS {
            break;
        }
    }
    for q in genre.3 {
        if let Ok(mut got) = gb_shelf(f, None, Some(q), true, SHELF_ITEMS).await {
            items.append(&mut got);
        }
    }
    let mut out = dedupe_items(items);
    out.truncate(SHELF_ITEMS);
    out
}

async fn standard_new(f: &dyn Fetcher) -> Result<Vec<Value>, String> {
    let body = f.get(&format!("{SE}/feeds/atom/new-releases")).await?;
    let mut items = dedupe_items(parse_standard_atom(&body));
    items.truncate(SHELF_ITEMS);
    Ok(items)
}

async fn audiobooks(f: &dyn Fetcher) -> Result<Vec<Value>, String> {
    let url = url_with(
        &format!("{IA}/advancedsearch.php"),
        &[
            ("q", "collection:librivoxaudio"),
            ("fl[]", "identifier"),
            ("fl[]", "title"),
            ("fl[]", "creator"),
            ("fl[]", "downloads"),
            ("sort[]", "downloads desc"),
            ("rows", "24"),
            ("page", "1"),
            ("output", "json"),
        ],
    );
    let body = f.get(&url).await?;
    let data: Value = serde_json::from_slice(&body).map_err(|_| "archive.org sent something that was not JSON.".to_string())?;
    Ok(dedupe_items(parse_archive_search(&data)))
}

async fn shelf(id: &str, label: &str, fut: BoxFuture<'_, Result<Vec<Value>, String>>) -> Value {
    let items = match fut.await {
        Ok(items) => items,
        Err(_) => Vec::new(),
    };
    let mut out = json!({ "id": id, "title": label, "items": items });
    if out["items"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
        out["note"] = json!("This shelf is quiet right now.");
    }
    out
}

async fn build_home_with(f: &dyn Fetcher) -> Value {
    let mut jobs: Vec<(&'static str, &'static str, BoxFuture<'_, Result<Vec<Value>, String>>)> = Vec::new();
    jobs.push(("popular", "Popular", Box::pin(gb_shelf(f, None, None, true, SHELF_ITEMS))));
    for g in GENRES {
        jobs.push((g.0, g.1, Box::pin(async move { Ok::<Vec<Value>, String>(gb_genre(f, g).await) })));
    }
    jobs.push(("standard", "New from Standard Ebooks", Box::pin(standard_new(f))));
    jobs.push(("audiobooks", "Audiobooks", Box::pin(audiobooks(f))));

    let shelves = futures::future::join_all(jobs.into_iter().map(|(id, label, fut)| shelf(id, label, fut))).await;
    let genres: Vec<Value> = GENRES.iter().map(|g| json!({ "id": g.0, "title": g.1 })).collect();
    json!({ "shelves": shelves, "genres": genres, "at": crate::store::now() })
}

fn shelves_empty(data: &Value) -> bool {
    data["shelves"]
        .as_array()
        .map(|shelves| shelves.iter().all(|s| s["items"].as_array().map(|a| a.is_empty()).unwrap_or(true)))
        .unwrap_or(true)
}

async fn home(kit: &Kit) -> Reply {
    if let Some(hit) = cached("home") {
        return Reply::ok(hit);
    }
    if let Some((at, disk)) = disk_home(kit) {
        let age = crate::store::now() - at;
        if age >= 0.0 && age < TTL.as_secs_f64() && !shelves_empty(&disk) {
            cache_put("home", disk.clone());
            return Reply::ok(disk);
        }
    }
    let data = build_home_with(&*HTTP).await;
    if shelves_empty(&data) {
        if let Some((_, mut stale)) = disk_home(kit) {
            stale["stale"] = json!(true);
            return Reply::ok(stale);
        }
    }
    cache_put("home", data.clone());
    store_home(kit, &data);
    Reply::ok(data)
}

// ---------------------------------------------------------------- search

async fn search(_kit: &Kit, req: &Request<'_>) -> Reply {
    let q: String = req.q("q").trim().chars().take(100).collect();
    let source = {
        let s = req.q("source");
        if s.trim().is_empty() { "gutenberg".to_string() } else { s.trim().to_lowercase() }
    };
    let limit = req.qn("limit", SHELF_ITEMS as i64).clamp(1, 48) as usize;
    if q.is_empty() {
        return Reply::err(400, "Type something to search for.");
    }
    let items = match source.as_str() {
        "gutenberg" => match gb_shelf(&*HTTP, None, Some(&q), false, limit).await {
            Ok(items) => items,
            Err(e) => return Reply::err(502, e),
        },
        "standard" => {
            let url = url_with(&format!("{SE}/ebooks"), &[("query", &q)]);
            match HTTP.get(&url).await {
                Ok(body) => {
                    let mut items = dedupe_items(parse_standard_search(&String::from_utf8_lossy(&body)));
                    items.truncate(limit);
                    items
                }
                Err(e) => return Reply::err(502, e),
            }
        }
        "librivox" => match lv_search(&*HTTP, &q, limit).await {
            Ok(items) => items,
            Err(e) => return Reply::err(502, e),
        },
        _ => return Reply::err(400, "Search in gutenberg, standard or librivox."),
    };
    Reply::ok(json!({ "q": q, "source": source, "items": items }))
}

async fn lv_search(f: &dyn Fetcher, q: &str, limit: usize) -> Result<Vec<Value>, String> {
    static SANITIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"["\\()\[\]:]"#).unwrap());
    let safe = SANITIZE.replace_all(q, " ").trim().to_string();
    if safe.is_empty() {
        return Ok(Vec::new());
    }
    let query = format!("collection:librivoxaudio AND title:({safe})");
    let rows = limit.to_string();
    let url = url_with(
        &format!("{IA}/advancedsearch.php"),
        &[
            ("q", &query),
            ("fl[]", "identifier"),
            ("fl[]", "title"),
            ("fl[]", "creator"),
            ("fl[]", "downloads"),
            ("sort[]", "downloads desc"),
            ("rows", &rows),
            ("page", "1"),
            ("output", "json"),
        ],
    );
    let body = f.get(&url).await?;
    let data: Value = serde_json::from_slice(&body).map_err(|_| "archive.org sent something that was not JSON.".to_string())?;
    let mut items = dedupe_items(parse_archive_search(&data));
    items.truncate(limit);
    Ok(items)
}

// ---------------------------------------------------------------- adding books

fn existing_doc(kit: &Kit, source: &str) -> Option<Value> {
    let want = source.trim_end_matches('/');
    kit.store().list_docs().ok()?.into_iter().find(|d| d.get("source").and_then(|s| s.as_str()).unwrap_or("").trim_end_matches('/') == want)
}

async fn add(kit: &Kit, body: &Value) -> Reply {
    let source = body.get("source").and_then(|v| v.as_str()).unwrap_or("").trim().to_lowercase();
    let ident = body.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if ident.is_empty() {
        return Reply::err(400, "Which book?");
    }
    let subjects: Vec<String> = body
        .get("subjects")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|s| s.as_str()).filter(|s| !s.is_empty()).map(|s| s.chars().take(80).collect()).take(6).collect())
        .unwrap_or_default();
    let result = match source.as_str() {
        "gutenberg" => add_gutenberg(kit, &ident, &subjects).await,
        "standard" => add_standard(kit, &ident, body.get("epub").and_then(|v| v.as_str()).unwrap_or(""), &subjects).await,
        "librivox" => add_librivox(kit, &ident, subjects).await,
        _ => return Reply::err(400, "Books come from gutenberg, standard or librivox."),
    };
    match result {
        Ok(value) => Reply::ok(value),
        Err((status, message)) => Reply::err(status, message),
    }
}

async fn add_gutenberg(kit: &Kit, ident: &str, subjects: &[String]) -> Result<Value, (u16, String)> {
    static NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)").unwrap());
    let caps = NUM.captures(ident).ok_or((400, "That is not a Gutenberg book number.".to_string()))?;
    let gid: u64 = caps[1].parse().map_err(|_| (400, "That is not a Gutenberg book number.".to_string()))?;
    let src = format!("{GB}/ebooks/{gid}");
    if let Some(have) = existing_doc(kit, &src) {
        return Ok(json!({ "doc": have, "existing": true }));
    }
    let http = Http::new(90);
    let bytes = http
        .get(&format!("{GB}/ebooks/{gid}.epub3.images"))
        .await
        .map_err(|e| (502, e))?;
    let mut doc = import::from_epub(&bytes, &format!("pg{gid}.epub")).map_err(|e| (422, e.0))?;
    doc.source = src;
    let extra = json!({ "explore_source": "gutenberg", "gid": gid, "subjects": subjects });
    let row = kit.save_new_doc(&doc, Some(extra)).map_err(|e| (500, e))?;
    Ok(json!({ "doc": row, "existing": false }))
}

fn is_standard_ebooks_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else { return false };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str() else { return false };
    crate::import::net::is_host_or_sub(&host.to_lowercase(), "standardebooks.org")
}

async fn se_epub_bytes(f: &dyn Fetcher, url: &str) -> Option<Vec<u8>> {
    static URL_PARAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"url=([^"'\s]+download-token=[^"'\s]+)"#).unwrap());
    static HREF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"href="([^"]+download-token=[^"]+)""#).unwrap());
    let body = f.get(url).await.ok()?;
    if body.starts_with(b"PK") {
        return Some(body);
    }
    let text = String::from_utf8_lossy(&body);
    let captured = URL_PARAM.captures(&text).or_else(|| HREF.captures(&text))?;
    let joined = Url::parse(url).ok()?.join(&html_unescape(&captured[1])).ok()?;
    if !is_standard_ebooks_url(joined.as_str()) {
        return None;
    }
    let body2 = f.get(joined.as_str()).await.ok()?;
    body2.starts_with(b"PK").then_some(body2)
}

fn html_unescape(text: &str) -> String {
    text.replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">")
}

async fn add_standard(kit: &Kit, ident: &str, epub: &str, subjects: &[String]) -> Result<Value, (u16, String)> {
    let path = Url::parse(ident)
        .or_else(|_| {
            if ident.starts_with('/') {
                Url::parse(&format!("{SE}{ident}"))
            } else {
                Err(url::ParseError::RelativeUrlWithoutBase)
            }
        })
        .ok()
        .map(|u| u.path().trim_end_matches('/').to_string())
        .unwrap_or_default();
    if !path.starts_with("/ebooks/") || path.contains("..") {
        return Err((400, "That is not a Standard Ebooks book.".to_string()));
    }
    let src = format!("{SE}{path}");
    if let Some(have) = existing_doc(kit, &src) {
        return Ok(json!({ "doc": have, "existing": true }));
    }
    let url = if is_standard_ebooks_url(epub) { epub.to_string() } else { se_epub(&path) };
    let http = Http::new(90);
    let mut data = None;
    for attempt in 0..2u64 {
        data = se_epub_bytes(&http, &url).await;
        if data.is_some() {
            break;
        }
        if attempt + 1 < 2 {
            tokio::time::sleep(Duration::from_millis(1500 * (attempt + 1))).await;
        }
    }
    let data = data.ok_or((502, "Standard Ebooks did not hand over the file.".to_string()))?;
    let file = format!("{}.epub", path.rsplit('/').next().unwrap_or("book"));
    let mut doc = import::from_epub(&data, &file).map_err(|e| (422, e.0))?;
    doc.source = src;
    let extra = json!({ "explore_source": "standard", "subjects": subjects, "standard_path": path });
    let row = kit.save_new_doc(&doc, Some(extra)).map_err(|e| (500, e))?;
    Ok(json!({ "doc": row, "existing": false }))
}

fn lv_authors(book: &Value) -> String {
    let mut names = Vec::new();
    if let Some(authors) = book.get("authors").and_then(|a| a.as_array()) {
        for a in authors {
            let name = format!(
                "{} {}",
                a.get("first_name").and_then(|v| v.as_str()).unwrap_or(""),
                a.get("last_name").and_then(|v| v.as_str()).unwrap_or("")
            );
            let name = name.trim();
            if !name.is_empty() {
                names.push(name.to_string());
            }
        }
    }
    names.join(", ").chars().take(200).collect()
}

fn archive_id(url: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"archive\.org/(?:details|download|compress)/([^/?#]+)").unwrap());
    RE.captures(url).map(|c| c[1].to_string()).unwrap_or_default()
}

fn to_segment_doc(d: &Doc) -> segment::Doc {
    segment::Doc {
        title: d.title.clone(),
        author: d.author.clone(),
        kind: d.kind.as_str().to_string(),
        source: d.source.clone(),
        chapters: d
            .chapters
            .iter()
            .map(|c| segment::Chapter {
                title: c.title.clone(),
                blocks: c
                    .blocks
                    .iter()
                    .map(|b| segment::Block {
                        kind: b.kind.as_str().to_string(),
                        text: b.text.clone(),
                        skip: b.skip,
                        role: b.role.map(|r| r as i64),
                        cue: b.cue.clone(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// Save a LibriVox document as an `audiobook`: the body is its chapter list, its "length"
/// is listening time, and the mp3s live in `extra.sections`.
fn save_audiobook(kit: &Kit, doc: &Doc, extra: Value, total_seconds: f64) -> Result<Value, (u16, String)> {
    let body = kit.build_body(&to_segment_doc(doc));
    if body.segments.is_empty() {
        return Err((422, "Nothing to read in that document.".to_string()));
    }
    let doc_id = new_id(if doc.title.trim().is_empty() { "Audiobook" } else { &doc.title });
    let cover = match &doc.cover {
        Some(bytes) => {
            let name = format!("{doc_id}.jpg");
            std::fs::write(kit.store().covers_dir().join(&name), bytes).ok().map(|_| name).unwrap_or_default()
        }
        None => String::new(),
    };
    let meta = DocMeta {
        title: doc.title.trim().chars().take(200).collect(),
        author: doc.author.trim().chars().take(200).collect(),
        kind: "audiobook".to_string(),
        source: doc.source.clone(),
        cover,
        created: Some(crate::store::now()),
        voice: String::new(),
        extra,
    };
    kit.store().save_doc(&doc_id, &meta, &body).map_err(|e| (500, format!("Could not save that document ({e}).")))?;
    let minutes = round1(total_seconds / 60.0);
    let _ = kit.store().tx(|c| {
        c.execute("update docs set minutes = ?1 where id = ?2", rusqlite::params![minutes, doc_id]).map(|_| ()).map_err(Into::into)
    });
    kit.store()
        .doc_row(&doc_id)
        .map_err(|e| (500, format!("The document was saved but could not be read back ({e}).")))?
        .ok_or((500, "The document was saved but could not be read back.".to_string()))
}

async fn add_librivox(kit: &Kit, ident: &str, mut subjects: Vec<String>) -> Result<Value, (u16, String)> {
    let http = Http::new(60);
    let sections: Vec<Value>;
    let title: String;
    let author: String;
    let cover: String;
    let src: String;
    let mut librivox_id = String::new();
    let mut librivox_url = String::new();
    if ident.chars().all(|c| c.is_ascii_digit()) && !ident.is_empty() {
        let url = url_with(LV, &[("format", "json"), ("extended", "1"), ("id", ident)]);
        let body = http.get(&url).await.map_err(|e| (502, e))?;
        let data: Value = serde_json::from_slice(&body).map_err(|_| (502, "LibriVox sent something that was not JSON.".to_string()))?;
        let book = data.get("books").and_then(|b| b.as_array()).and_then(|b| b.first()).cloned();
        let book = book.ok_or((404, "LibriVox does not know that recording.".to_string()))?;
        sections = parse_librivox_sections(&book);
        title = clean(book.get("title").and_then(|v| v.as_str()).unwrap_or(&format!("LibriVox {ident}")));
        author = lv_authors(&book);
        let archive = archive_id(book.get("url_iarchive").and_then(|v| v.as_str()).unwrap_or(""));
        cover = if archive.is_empty() { String::new() } else { format!("{IA}/services/img/{archive}") };
        src = book
            .get("url_librivox")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://librivox.org/{ident}"))
            .trim_end_matches('/')
            .to_string();
        librivox_id = ident.to_string();
        librivox_url = src.clone();
        if subjects.is_empty() {
            subjects = book
                .get("genres")
                .and_then(|g| g.as_array())
                .map(|gs| gs.iter().filter_map(|g| g.get("name").and_then(|v| v.as_str()).map(str::to_string)).collect())
                .unwrap_or_default();
        }
    } else {
        let ident = ident.trim();
        let body = http.get(&format!("{IA}/metadata/{}", quote_component(ident))).await.map_err(|e| (502, e))?;
        let data: Value = serde_json::from_slice(&body).map_err(|_| (502, "archive.org sent something that was not JSON.".to_string()))?;
        sections = parse_archive_sections(&data, ident);
        let md = data.get("metadata").cloned().unwrap_or_else(|| json!({}));
        title = clean(md.get("title").and_then(|v| v.as_str()).unwrap_or(ident));
        let creator = match md.get("creator") {
            Some(Value::Array(a)) => a.first().and_then(|v| v.as_str()).unwrap_or("").to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        author = clean(&creator);
        let qid = quote_component(ident);
        cover = format!("{IA}/services/img/{qid}");
        src = format!("{IA}/details/{qid}");
        static LV_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://librivox\.org/[^\s"'<>]+"#).unwrap());
        if let Some(m) = LV_URL.find(md.get("description").and_then(|v| v.as_str()).unwrap_or("")) {
            librivox_url = m.as_str().trim_end_matches('/').to_string();
        }
    }
    if sections.is_empty() {
        return Err((422, "That recording has no playable chapters.".to_string()));
    }
    if let Some(have) = existing_doc(kit, &src) {
        return Ok(json!({ "doc": have, "existing": true }));
    }
    let cover_bytes = if cover.is_empty() { None } else { http.get(&cover).await.ok() };
    let mut blocks = vec![Block::h("Chapters")];
    for s in &sections {
        blocks.push(Block::h(s.get("title").and_then(|v| v.as_str()).unwrap_or("Section")));
    }
    let mut doc = Doc::new(title.clone(), DocKind::Url, vec![Chapter::new("Chapters", blocks)]);
    doc.author = author.clone();
    doc.kind = DocKind::Url; // stored as `audiobook` by save_audiobook
    doc.source = src.clone();
    if let Some(bytes) = cover_bytes {
        doc.cover = Some(bytes);
        doc.cover_ext = "jpg".to_string();
    }
    let total: f64 = sections.iter().map(|s| s.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0)).sum();
    let narrators: Vec<String> = {
        let mut set: Vec<String> = Vec::new();
        for s in &sections {
            if let Some(rs) = s.get("readers").and_then(|v| v.as_array()) {
                for r in rs {
                    if let Some(name) = r.as_str() {
                        if !name.is_empty() && !set.iter().any(|x| x == name) {
                            set.push(name.to_string());
                        }
                    }
                }
            }
        }
        set.sort();
        set.truncate(8);
        set
    };
    let extra = json!({
        "explore_source": "librivox",
        "sections": sections,
        "librivox_id": librivox_id,
        "librivox_url": librivox_url,
        "total_seconds": round1(total),
        "subjects": subjects.iter().take(6).cloned().collect::<Vec<_>>(),
        "narrators": narrators,
    });
    let row = save_audiobook(kit, &doc, extra, total)?;
    Ok(json!({ "doc": row, "existing": false }))
}

// ---------------------------------------------------------------- audiobooks

fn audiobook_parts(kit: &Kit, doc_id: &str) -> Result<(Value, Vec<Value>), Reply> {
    let Some((meta, _body)) = kit.doc(doc_id) else {
        return Err(Reply::err(404, "That audiobook is not in the library."));
    };
    if meta.get("kind").and_then(|k| k.as_str()) != Some("audiobook") {
        return Err(Reply::err(400, "That document is not an audiobook."));
    }
    let sections = meta
        .get("extra")
        .and_then(|e| e.get("sections"))
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    if sections.is_empty() {
        return Err(Reply::err(404, "That audiobook has no chapters."));
    }
    Ok((meta, sections))
}

fn audiobook(kit: &Kit, doc_id: &str) -> Reply {
    let (meta, sections) = match audiobook_parts(kit, doc_id) {
        Ok(parts) => parts,
        Err(reply) => return reply,
    };
    let pos = kit.kv_get("explore", &format!("pos:{doc_id}")).unwrap_or_else(|| json!({}));
    let rows: Vec<Value> = sections
        .iter()
        .enumerate()
        .map(|(i, s)| {
            json!({
                "n": i,
                "title": s.get("title").cloned().unwrap_or(Value::Null),
                "url": s.get("url").cloned().unwrap_or(Value::Null),
                "duration": s.get("duration").cloned().unwrap_or(json!(0)),
                "readers": s.get("readers").cloned().unwrap_or(json!([])),
            })
        })
        .collect();
    let total: f64 = sections.iter().map(|s| s.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0)).sum();
    Reply::ok(json!({
        "doc": {
            "id": meta.get("id").cloned().unwrap_or(Value::Null),
            "title": meta.get("title").cloned().unwrap_or(Value::Null),
            "author": meta.get("author").cloned().unwrap_or(Value::Null),
            "cover": meta.get("cover").cloned().unwrap_or(json!("")),
            "kind": meta.get("kind").cloned().unwrap_or(Value::Null),
        },
        "sections": rows,
        "total": round1(total),
        "narrators": meta.get("extra").and_then(|e| e.get("narrators")).cloned().unwrap_or(json!([])),
        "position": {
            "section": pos.get("section").and_then(|v| v.as_i64()).unwrap_or(0),
            "seconds": pos.get("seconds").and_then(|v| v.as_f64()).unwrap_or(0.0),
            "updated": pos.get("updated").cloned().unwrap_or(Value::Null),
        },
    }))
}

fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn save_position(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    let (_meta, sections) = match audiobook_parts(kit, doc_id) {
        Ok(parts) => parts,
        Err(reply) => return reply,
    };
    let Some(section) = number(body.get("section")) else {
        return Reply::err(400, "Position needs a chapter and a time.");
    };
    let Some(seconds) = number(body.get("seconds")) else {
        return Reply::err(400, "Position needs a chapter and a time.");
    };
    let last = sections.len().saturating_sub(1) as i64;
    let n = (section as i64).clamp(0, last) as usize;
    let raw_limit = sections[n].get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let limit = if raw_limit > 0.0 { raw_limit } else { 86400.0 };
    let seconds = round1(seconds.clamp(0.0, limit));
    let value = json!({ "section": n, "seconds": seconds, "updated": crate::store::now() });
    let _ = kit.kv_set("explore", &format!("pos:{doc_id}"), &value);
    let mut out = value;
    out["doc"] = json!(doc_id);
    Reply::ok(out)
}

fn audio(kit: &Kit, doc_id: &str, n: &str) -> Reply {
    let (_meta, sections) = match audiobook_parts(kit, doc_id) {
        Ok(parts) => parts,
        Err(reply) => return reply,
    };
    let Ok(n) = n.parse::<usize>() else { return Reply::err(404, "That chapter does not exist.") };
    let Some(section) = sections.get(n) else { return Reply::err(404, "That chapter does not exist.") };
    Reply::ok(json!({
        "doc": doc_id,
        "n": n,
        "url": section.get("url").cloned().unwrap_or(Value::Null),
        "direct": true,
    }))
}

// ---------------------------------------------------------------- covers

const COVER_HOSTS: &[&str] = &["gutenberg.org", "standardebooks.org", "archive.org"];

fn cover(req: &Request<'_>) -> Reply {
    let url = req.q("u").trim().to_string();
    let parsed = Url::parse(&url).ok();
    let host = parsed.as_ref().and_then(|u| u.host_str()).unwrap_or("").to_lowercase();
    let ok_scheme = parsed.as_ref().map(|u| u.scheme() == "https").unwrap_or(false);
    let ok_host = COVER_HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")));
    if !ok_scheme || !ok_host {
        return Reply::err(400, "That is not a catalogue cover.");
    }
    Reply::ok(json!({ "url": url }))
}

// ---------------------------------------------------------------- more like this

async fn similar_for(meta: &Value, limit: usize, f: &dyn Fetcher) -> Value {
    let extra = meta.get("extra").cloned().unwrap_or_else(|| json!({}));
    let author = author_key(meta.get("author").and_then(|v| v.as_str()).unwrap_or(""));
    let mut subjects: Vec<String> = extra
        .get("subjects")
        .and_then(|s| s.as_array())
        .map(|a| a.iter().filter_map(|s| s.as_str()).filter(|s| !s.is_empty()).take(2).map(str::to_string).collect())
        .unwrap_or_default();
    static OWN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/ebooks/(\d+)").unwrap());
    let own_gid: u64 = meta
        .get("source")
        .and_then(|v| v.as_str())
        .and_then(|s| OWN.captures(s))
        .and_then(|c| c[1].parse().ok())
        .unwrap_or(0);
    let mut lists: Vec<Vec<Value>> = Vec::new();
    if own_gid > 0 {
        if let Ok(record) = f.get(&format!("{GB}/ebooks/{own_gid}.opds")).await {
            let found = parse_gutenberg_subjects(&record);
            if !found.is_empty() {
                subjects = found;
            }
            let related = parse_gutenberg_related(&record);
            let mut futures = Vec::new();
            for href in related {
                let url = if href.starts_with("http") { href } else { format!("{GB}{href}") };
                futures.push(async move { f.get(&url).await });
            }
            for body in futures::future::join_all(futures).await {
                if let Ok(body) = body {
                    lists.push(parse_gutenberg_opds(&body));
                }
            }
        }
    }
    if lists.iter().map(Vec::len).sum::<usize>() < limit {
        static SANITIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"["\\()\[\]:]"#).unwrap());
        let mut queries: Vec<String> = subjects.iter().map(|s| format!("subject:\"{s}\"")).collect();
        let title_q: String = SANITIZE
            .replace_all(meta.get("title").and_then(|v| v.as_str()).unwrap_or(""), " ")
            .trim()
            .chars()
            .take(80)
            .collect();
        if !title_q.is_empty() {
            queries.push(title_q);
        }
        if !author.is_empty() {
            queries.push(format!("author:\"{author}\""));
        }
        let mut futures = Vec::new();
        for q in queries.into_iter().filter(|q| !q.trim().is_empty()) {
            futures.push(async move { gb_shelf(f, None, Some(&q), false, limit).await });
        }
        for result in futures::future::join_all(futures).await {
            if let Ok(items) = result {
                lists.push(items);
            }
        }
    }
    let items = mix_lists(&lists, limit, own_gid, meta.get("title").and_then(|v| v.as_str()).unwrap_or(""));
    json!({ "doc": meta.get("id").cloned().unwrap_or(Value::Null), "by": { "author": author, "subjects": subjects }, "items": items })
}

async fn similar(kit: &Kit, doc_id: &str, req: &Request<'_>) -> Reply {
    let Some((meta, _body)) = kit.doc(doc_id) else {
        return Reply::err(404, "That document is not in the library.");
    };
    let limit = req.qn("limit", 12).clamp(1, 24) as usize;
    let key = if limit == 12 { format!("similar:{doc_id}") } else { format!("similar:{doc_id}:{limit}") };
    if let Some(hit) = cached(&key) {
        return Reply::ok(hit);
    }
    let out = similar_for(&meta, limit, &*HTTP).await;
    cache_put(&key, out.clone());
    Reply::ok(out)
}

// ---------------------------------------------------------------- router

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", ["home"]) => home(kit).await,
            ("GET", ["search"]) => search(kit, &req).await,
            ("POST", ["add"]) => add(kit, req.body).await,
            ("GET", ["audiobook", doc]) => audiobook(kit, doc),
            ("POST", ["audiobook", doc, "position"]) => save_position(kit, doc, req.body),
            ("GET", ["audiobook", doc, n, "audio"]) => audio(kit, doc, n),
            ("GET", ["cover"]) => cover(&req),
            ("GET", ["similar", doc]) => similar(kit, doc, &req).await,
            _ => Reply::not_found(),
        }
    })
}

// Keep the doc-kind import used in the audiobook path explicit: `Doc::new` already defaults
// to `Txt`, and `save_audiobook` writes `kind = "audiobook"` into the library row.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::AppState;
    use crate::plugins::{self, kit::{Kit, Request}};
    use serde_json::json;
    use std::collections::{HashMap, HashSet};

    static TEST_CACHE_LOCK: Mutex<()> = Mutex::new(());

    fn fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../ref-python/tests/fixtures")
            .join(name);
        std::fs::read(path).expect("fixture")
    }

    fn kit() -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        (dir, Kit::new(state))
    }

    async fn call(kit: &Kit, method: &str, path: &str, body: Value) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q = HashMap::new();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    async fn call_q(kit: &Kit, path: &str, query: &[(&str, &str)]) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q: HashMap<String, String> = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let body = json!(null);
        let req = Request { method: "GET", parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    /// A fetcher backed by saved fixtures and a fixed failure list.
    struct Fixture {
        ok: Vec<(&'static str, Vec<u8>)>,
        fail: Vec<&'static str>,
    }

    impl Fetcher for Fixture {
        fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            let found = self.ok.iter().find(|(needle, _)| url.contains(needle)).map(|(_, body)| body.clone());
            let fail = self.fail.iter().any(|needle| url.contains(needle));
            Box::pin(async move {
                if fail {
                    Err(format!("{url} is down"))
                } else {
                    found.ok_or_else(|| format!("no fixture for {url}"))
                }
            })
        }
    }

    // ------------------------------------------------------------ parsers

    #[test]
    fn gutenberg_bookshelf_parses_books_and_skips_navigation() {
        let items = parse_gutenberg_opds(&fixture("explore_bookshelf.opds"));
        assert_eq!(items.len(), 25);
        let first = &items[0];
        assert_eq!(first["source"], "gutenberg");
        assert_eq!(first["gid"].as_u64().unwrap(), first["id"].as_str().unwrap().parse::<u64>().unwrap());
        assert!(!first["title"].as_str().unwrap().is_empty());
        assert!(!first["author"].as_str().unwrap().is_empty());
        assert!(first["cover"].as_str().unwrap().ends_with(&format!("pg{}.cover.medium.jpg", first["gid"])));
        assert!(items.iter().all(|it| !it["title"].as_str().unwrap().contains("/ebooks/")));
    }

    #[test]
    fn gutenberg_search_feed_skips_sort_and_subject_entries() {
        let items = parse_gutenberg_opds(&fixture("explore_opds_subject.xml"));
        assert_eq!(items.len(), 4);
        assert!(items.iter().all(|it| it["gid"].as_u64().unwrap() > 0));
    }

    #[test]
    fn standard_ebooks_atom_has_epub_and_cover() {
        let items = parse_standard_atom(&fixture("explore_se_new.xml"));
        assert_eq!(items.len(), 15);
        let first = &items[0];
        assert!(first["id"].as_str().unwrap().starts_with("/ebooks/"));
        assert!(!first["author"].as_str().unwrap().is_empty());
        let epub = first["epub"].as_str().unwrap();
        assert!(epub.starts_with("https://standardebooks.org/ebooks/") && epub.contains(".epub?"));
        assert!(first["cover"].as_str().unwrap().starts_with("https://standardebooks.org/"));
        assert!(!first["subjects"].as_array().unwrap().is_empty());
    }

    #[test]
    fn standard_ebooks_search_page_parses_title_author_cover_and_epub() {
        let items = parse_standard_search(&String::from_utf8_lossy(&fixture("explore_se_search.html")));
        assert_eq!(items.len(), 9);
        let hit = items.iter().find(|it| it["title"] == "The Casebook of Sherlock Holmes").expect("book");
        assert_eq!(hit["author"], "Arthur Conan Doyle");
        assert!(hit["cover"].as_str().unwrap().starts_with("https://standardebooks.org/images/covers/"));
        assert_eq!(
            hit["epub"],
            "https://standardebooks.org/ebooks/arthur-conan-doyle/the-casebook-of-sherlock-holmes/downloads/arthur-conan-doyle_the-casebook-of-sherlock-holmes.epub?source=explore"
        );
    }

    #[test]
    fn standard_epub_url_is_built_from_the_book_path() {
        assert_eq!(
            se_epub("/ebooks/a-a-milne/when-we-were-very-young"),
            "https://standardebooks.org/ebooks/a-a-milne/when-we-were-very-young/downloads/a-a-milne_when-we-were-very-young.epub?source=explore"
        );
    }

    #[test]
    fn librivox_sections_keep_title_url_and_seconds() {
        let data: Value = serde_json::from_slice(&fixture("explore_librivox.json")).unwrap();
        let book = &data["books"][0];
        let sections = parse_librivox_sections(book);
        assert_eq!(sections.len(), 37);
        assert!(sections[0]["url"].as_str().unwrap().starts_with("https://www.archive.org/download/"));
        assert!((sections[0]["duration"].as_f64().unwrap() - 1132.0).abs() < 0.01);
        let sum: f64 = sections.iter().map(|s| s["duration"].as_f64().unwrap()).sum();
        assert!((sum - 47204.0).abs() <= 5.0);
        assert_eq!(sections[0]["readers"], json!(["Chris Goringe"]));
    }

    #[test]
    fn archive_item_sections_skip_duplicate_low_bitrate_files() {
        let meta: Value = serde_json::from_slice(&fixture("explore_archive_item.json")).unwrap();
        let sections = parse_archive_sections(&meta, "art_of_war_librivox");
        assert_eq!(sections.len(), 7);
        assert!(sections[0]["title"].as_str().unwrap().starts_with("1 Laying Plans"));
        let url = sections[0]["url"].as_str().unwrap();
        assert!(url.ends_with(".mp3") && url.contains("art_of_war_librivox"));
        assert!(sections[0]["duration"].as_f64().unwrap() > 300.0);
    }

    #[test]
    fn archive_search_rows_become_audiobooks() {
        let data = json!({ "response": { "docs": [
            { "identifier": "art_of_war_librivox", "title": "The Art of War", "creator": "Sun Tzu", "downloads": 5 },
            { "identifier": "x", "title": "Two", "creator": ["A", "B"] },
            { "title": "no identifier" },
        ]}});
        let items = parse_archive_search(&data);
        assert_eq!(items.iter().map(|i| i["id"].as_str().unwrap()).collect::<Vec<_>>(), vec!["art_of_war_librivox", "x"]);
        assert_eq!(items[1]["author"], "A");
        assert!(items[0]["cover"].as_str().unwrap().ends_with("/services/img/art_of_war_librivox"));
    }

    #[test]
    fn gutenberg_record_gives_subjects_and_related_indexes() {
        let raw = fixture("explore_gutenberg_record.opds");
        let subjects = parse_gutenberg_subjects(&raw);
        assert!(subjects.iter().any(|s| s == "Love stories"));
        let related = parse_gutenberg_related(&raw);
        assert!(!related.is_empty() && related[0].starts_with("/ebooks/author/"));
        assert!(related.iter().any(|r| r.contains("/ebooks/subject/")));
        assert!(related.len() <= 4);
    }

    #[test]
    fn seconds_accepts_numbers_and_clock_strings() {
        assert_eq!(seconds(Some(&json!(1132))), 1132.0);
        assert_eq!(seconds(Some(&json!("1132"))), 1132.0);
        assert_eq!(seconds(Some(&json!("08:26"))), 506.0);
        assert_eq!(seconds(Some(&json!("1:02:03"))), 3723.0);
        assert_eq!(seconds(Some(&json!(""))), 0.0);
    }

    #[test]
    fn author_key_strips_honorifics_and_life_dates() {
        assert_eq!(author_key("Sir Arthur Conan Doyle"), "Arthur Conan Doyle");
        assert_eq!(author_key("Jane Austen (1775-1817)"), "Jane Austen");
        assert_eq!(author_key(""), "");
    }

    // ------------------------------------------------------------ de-duplication

    #[test]
    fn dedupe_items_keeps_one_row_per_catalogue_id() {
        let items = vec![
            json!({"source":"gutenberg","id":"1","title":"A"}),
            json!({"source":"gutenberg","id":"1","title":"A again"}),
            json!({"source":"gutenberg","id":"2","title":"B"}),
            json!({"source":"standard","id":"1","title":"C"}),
        ];
        let out = dedupe_items(items);
        let keys: Vec<(&str, &str)> = out.iter().map(|it| (it["source"].as_str().unwrap(), it["id"].as_str().unwrap())).collect();
        assert_eq!(keys, vec![("gutenberg", "1"), ("gutenberg", "2"), ("standard", "1")]);
        assert_eq!(out[0]["title"], "A");
    }

    #[test]
    fn mix_lists_round_robins_and_drops_the_source_book() {
        let author = vec![
            json!({"gid":1,"title":"Emma","author":"Jane Austen"}),
            json!({"gid":2,"title":"Pride and Prejudice","author":"Jane Austen"}),
            json!({"gid":3,"title":"Emma","author":"Jane Austen"}),
        ];
        let subject = vec![
            json!({"gid":4,"title":"Middlemarch","author":"George Eliot"}),
            json!({"gid":5,"title":"Jane Eyre","author":"Charlotte Bronte"}),
        ];
        let out = mix_lists(&[author, subject], 4, 2, "Pride and Prejudice");
        assert_eq!(out.iter().map(|it| it["gid"].as_u64().unwrap()).collect::<Vec<_>>(), vec![1, 4, 5]);
        assert_eq!(out.iter().map(|it| it["title"].as_str().unwrap()).collect::<HashSet<_>>().len(), 3);
    }

    // ------------------------------------------------------------ shelves

    #[tokio::test]
    async fn home_survives_one_dead_source() {
        let fetcher = Fixture {
            ok: vec![("standardebooks.org/feeds", fixture("explore_se_new.xml"))],
            fail: vec!["gutenberg.org", "archive.org"],
        };
        let home = build_home_with(&fetcher).await;
        let shelves = home["shelves"].as_array().unwrap();
        assert!(shelves.len() >= 10);
        for s in shelves.iter().filter(|s| s["id"] != "standard") {
            assert!(s["items"].as_array().unwrap().is_empty(), "{s}");
            assert!(!s["note"].as_str().unwrap_or("").is_empty(), "{s}");
        }
        let standard = shelves.iter().find(|s| s["id"] == "standard").unwrap();
        assert!(!standard["items"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn home_is_cached_for_an_hour() {
        let _cache = TEST_CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_dir, kit) = kit();
        cache_clear();
        let seeded = json!({ "shelves": [{ "id": "popular", "title": "Popular", "items": [] }], "genres": [], "at": 0.0 });
        cache_put("home", seeded.clone());
        let (status, first) = call(&kit, "GET", "explore/home", json!(null)).await;
        let (_, second) = call(&kit, "GET", "explore/home", json!(null)).await;
        assert_eq!(status, 200);
        assert_eq!(first, second);
        assert_eq!(first, seeded);
        assert_eq!(first["shelves"][0]["id"], "popular");
    }

    // ------------------------------------------------------------ routes

    #[tokio::test]
    async fn adding_a_book_that_is_already_in_the_library_does_not_download_again() {
        let (_dir, kit) = kit();
        let mut doc = import::from_text("Hello there.", "Existing", "epub").unwrap();
        doc.kind = DocKind::Epub;
        doc.source = "https://www.gutenberg.org/ebooks/4242".to_string();
        let row = kit.save_new_doc(&doc, Some(json!({}))).unwrap();
        let (status, got) = call(&kit, "POST", "explore/add", json!({"source":"gutenberg","id":"4242"})).await;
        assert_eq!(status, 200, "{got}");
        assert_eq!(got["existing"], true);
        assert_eq!(got["doc"]["id"], row["id"]);
    }

    fn audiobook_doc(kit: &Kit, sections: &Value, title: &str) -> Value {
        let mut blocks = vec![Block::h("Chapters")];
        for s in sections.as_array().unwrap() {
            blocks.push(Block::h(s["title"].as_str().unwrap()));
        }
        let mut doc = Doc::new(title, DocKind::Url, vec![Chapter::new("Chapters", blocks)]);
        doc.author = "An Author".to_string();
        doc.source = "https://example.org/ab".to_string();
        let total: f64 = sections.as_array().unwrap().iter().map(|s| s["duration"].as_f64().unwrap()).sum();
        let extra = json!({ "explore_source": "librivox", "sections": sections, "librivox_id": "",
                            "total_seconds": total, "subjects": ["War"] });
        save_audiobook(kit, &doc, extra, total).unwrap()
    }

    #[tokio::test]
    async fn audiobook_sections_and_resume_position() {
        let (_dir, kit) = kit();
        let sections = json!([
            {"title":"One","url":"https://archive.org/download/x/one.mp3","duration":300.0,"readers":["R"]},
            {"title":"Two","url":"https://archive.org/download/x/two.mp3","duration":240.0,"readers":[]},
        ]);
        let row = audiobook_doc(&kit, &sections, "A Book");
        let id = row["id"].as_str().unwrap();
        let (status, got) = call(&kit, "GET", &format!("explore/audiobook/{id}"), json!(null)).await;
        assert_eq!(status, 200, "{got}");
        assert_eq!(got["total"], 540.0);
        assert_eq!(got["sections"][0]["title"], "One");
        assert_eq!(got["sections"][1]["title"], "Two");
        assert_eq!(got["position"], json!({"section":0,"seconds":0.0,"updated":null}));

        let (_, saved) = call(&kit, "POST", &format!("explore/audiobook/{id}/position"), json!({"section":1,"seconds":12.5})).await;
        assert_eq!(saved["section"], 1);
        assert_eq!(saved["seconds"], 12.5);
        let (_, again) = call(&kit, "GET", &format!("explore/audiobook/{id}"), json!(null)).await;
        assert_eq!(again["position"]["section"], 1);
        assert_eq!(again["position"]["seconds"], 12.5);

        let (_, clamp) = call(&kit, "POST", &format!("explore/audiobook/{id}/position"), json!({"section":99,"seconds":-4})).await;
        assert_eq!(clamp["section"], 1);
        assert_eq!(clamp["seconds"], 0.0);
    }

    #[tokio::test]
    async fn audiobook_audio_returns_the_direct_url_and_rejects_a_bad_chapter() {
        let (_dir, kit) = kit();
        let sections = json!([
            {"title":"One","url":"https://archive.org/download/x/one.mp3","duration":300.0,"readers":[]},
            {"title":"Two","url":"https://archive.org/download/x/two.mp3","duration":240.0,"readers":[]},
        ]);
        let row = audiobook_doc(&kit, &sections, "A Book");
        let id = row["id"].as_str().unwrap();
        let (status, got) = call(&kit, "GET", &format!("explore/audiobook/{id}/0/audio"), json!(null)).await;
        assert_eq!(status, 200);
        assert_eq!(got["url"], "https://archive.org/download/x/one.mp3");
        assert_eq!(call(&kit, "GET", &format!("explore/audiobook/{id}/9/audio"), json!(null)).await.0, 404);
    }

    #[tokio::test]
    async fn audiobook_route_refuses_a_text_document() {
        let (_dir, kit) = kit();
        let doc = import::from_text("Some words here.", "Text", "paste").unwrap();
        let row = kit.save_new_doc(&doc, None).unwrap();
        let id = row["id"].as_str().unwrap();
        assert_eq!(call(&kit, "GET", &format!("explore/audiobook/{id}"), json!(null)).await.0, 400);
    }

    #[tokio::test]
    async fn search_validates_source_and_query() {
        let (_dir, kit) = kit();
        assert_eq!(call_q(&kit, "explore/search", &[("q", "")]).await.0, 400);
        assert_eq!(call_q(&kit, "explore/search", &[("q", "x"), ("source", "napster")]).await.0, 400);
    }

    #[tokio::test]
    async fn similar_uses_the_stored_author_and_subjects() {
        let _cache = TEST_CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_dir, kit) = kit();
        let mut doc = import::from_text("Words.", "A Study", "paste").unwrap();
        doc.author = "Sir Arthur Conan Doyle".to_string();
        let row = kit.save_new_doc(&doc, Some(json!({"explore_source":"standard","subjects":["Detective"]}))).unwrap();
        let id = row["id"].as_str().unwrap();
        let meta = kit.doc(id).unwrap().0;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        struct Record(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl Fetcher for Record {
            fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
                let url = url.to_string();
                let seen = self.0.clone();
                Box::pin(async move {
                    if let Some(q) = Url::parse(&url).ok().and_then(|u| {
                        u.query_pairs().find(|(k, _)| k == "query").map(|(_, v)| v.into_owned())
                    }) {
                        seen.lock().unwrap().push(q);
                    }
                    Ok(br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><entry><id>https://www.gutenberg.org/ebooks/1.opds</id><title>Other</title><content>X</content></entry></feed>"#.to_vec())
                })
            }
        }
        let out = similar_for(&meta, 12, &Record(seen.clone())).await;
        assert_eq!(out["by"]["author"], "Arthur Conan Doyle");
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|q| q == "subject:\"Detective\""), "{seen:?}");
        assert_eq!(out["items"][0]["gid"], 1);

        // and the route serves the cached answer without another fetch
        cache_clear();
        cache_put(&format!("similar:{id}"), out.clone());
        let (status, routed) = call(&kit, "GET", &format!("explore/similar/{id}"), json!(null)).await;
        assert_eq!(status, 200);
        assert_eq!(routed["items"][0]["gid"], 1);
    }

    #[tokio::test]
    async fn cover_route_only_accepts_catalogue_hosts() {
        let (_dir, kit) = kit();
        let (status, got) = call_q(&kit, "explore/cover", &[("u", "https://www.gutenberg.org/cache/epub/1/pg1.cover.medium.jpg")]).await;
        assert_eq!(status, 200);
        assert_eq!(got["url"], "https://www.gutenberg.org/cache/epub/1/pg1.cover.medium.jpg");
        assert_eq!(call_q(&kit, "explore/cover", &[("u", "https://evil.example/x.jpg")]).await.0, 400);
    }

    #[test]
    fn standard_ebooks_url_rejects_spoofed_hosts_and_http() {
        assert!(is_standard_ebooks_url("https://standardebooks.org/ebooks/a/b/downloads/x.epub"));
        assert!(!is_standard_ebooks_url("http://standardebooks.org/ebooks/a/b/downloads/x.epub"));
        assert!(!is_standard_ebooks_url("https://standardebooks.org.evil.example/ebooks/a/b"));
        assert!(!is_standard_ebooks_url("https://notstandardebooks.org/ebooks/a/b"));
    }

    #[test]
    fn registration_is_visible_to_the_app() {
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "explore").unwrap();
        assert_eq!(me["ok"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "explore" && w["css"] == true));
    }

    // ------------------------------------------------------------ live (opt-in)

    #[tokio::test]
    #[ignore]
    async fn live_home_builds_from_real_catalogues() {
        let home = build_home_with(&*HTTP).await;
        let shelves = home["shelves"].as_array().unwrap();
        let total: usize = shelves.iter().map(|s| s["items"].as_array().map(Vec::len).unwrap_or(0)).sum();
        println!("live explore home: {} shelves, {} items", shelves.len(), total);
        assert!(total > 0, "{home}");
    }

    #[tokio::test]
    #[ignore]
    async fn live_search_finds_a_gutenberg_book() {
        let items = gb_shelf(&*HTTP, None, Some("pride and prejudice"), false, 5).await.unwrap();
        let titles: Vec<&str> = items.iter().filter_map(|i| i["title"].as_str()).collect();
        println!("live gutenberg search: {titles:?}");
        assert!(!items.is_empty());
    }
}
