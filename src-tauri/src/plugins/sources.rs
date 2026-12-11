//! Sources: smart importers for the places ElevenReader reads.
//!
//! Port of `ref-python/features/sources.py`. One import route recognises the site, uses a
//! small adapter for it and falls back to `import::from_url` for everything else. Adapters
//! identify themselves as `BOT_UA`, wait between chapter requests, and stop at the first bot
//! wall instead of trying to get around it: a site that refuses this app is reported as
//! blocked, never evaded.
//!
//! Followed feeds live in `sources_feeds` and are refreshed every six hours by a background
//! task started lazily on the first Sources call (the app has no plugin setup hook). With no
//! followed feeds the loop does no work.

use super::kit::{BoxFuture, Kit, Plugin, Progress, Reply, Request};
use crate::import::{self, clean, Block, BlockKind, Chapter, Doc, DocKind};
use crate::segment::{self, ChapterSpan};
use crate::store::DocMeta;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, LazyLock, Mutex,
};
use std::time::Duration;
use url::Url;

pub fn plugin() -> Plugin {
    Plugin { name: "sources", title: "Sources", web: true, css: true, schema: SCHEMA, handle }
}

pub const SCHEMA: &str = "\
create table if not exists sources_feeds (
  url text primary key, title text not null default '', mode text not null default 'digest',
  last_seen real not null default 0, added real not null
);
";

const MAX_CHAPTERS: usize = 60;
const DEFAULT_FEED_ITEMS: usize = 10;
const REFRESH_SECONDS: u64 = 6 * 3600;
const FIRST_REFRESH_DELAY: u64 = 120;
const CHAPTER_PAUSE: Duration = Duration::from_millis(600);

// ---------------------------------------------------------------- http

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub url: String,
}

impl HttpResponse {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn json(&self) -> Result<Value, String> {
        serde_json::from_slice(&self.body).map_err(|_| "That service answered with something other than JSON.".to_string())
    }
}

pub trait Http: Send + Sync {
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<HttpResponse, String>>;
}

pub struct ReqwestHttp {
    client: reqwest::Client,
}

impl ReqwestHttp {
    fn new() -> ReqwestHttp {
        ReqwestHttp {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::limited(10))
                .timeout(Duration::from_secs(30))
                .build()
                .expect("http client"),
        }
    }
}

impl Http for ReqwestHttp {
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<HttpResponse, String>> {
        let client = self.client.clone();
        let url = url.to_string();
        Box::pin(async move {
            let response = client
                .get(&url)
                .header(reqwest::header::USER_AGENT, crate::import::web::BOT_UA)
                .header(reqwest::header::ACCEPT_LANGUAGE, "en")
                .header(reqwest::header::ACCEPT, "*/*")
                .send()
                .await
                .map_err(|e| format!("That site did not answer ({}).", e.without_url()))?;
            let status = response.status().as_u16();
            let final_url = response.url().to_string();
            let body = response.bytes().await.map_err(|e| format!("That site did not answer ({}).", e.without_url()))?.to_vec();
            Ok(HttpResponse { status, body, url: final_url })
        })
    }
}

static REAL_HTTP: LazyLock<Arc<dyn Http>> = LazyLock::new(|| Arc::new(ReqwestHttp::new()));

#[cfg(test)]
static TEST_HTTP: LazyLock<Mutex<Option<Arc<dyn Http>>>> = LazyLock::new(|| Mutex::new(None));

fn http() -> Arc<dyn Http> {
    #[cfg(test)]
    {
        if let Some(fake) = TEST_HTTP.lock().ok().and_then(|g| g.clone()) {
            return fake;
        }
    }
    REAL_HTTP.clone()
}

#[derive(Debug, Clone)]
pub enum SourceError {
    Blocked { site: String, detail: String },
    Failed(String),
}

impl SourceError {
    fn blocked(site: impl Into<String>, detail: impl Into<String>) -> SourceError {
        SourceError::Blocked { site: site.into(), detail: detail.into() }
    }
    fn message(&self) -> String {
        match self {
            SourceError::Blocked { site, detail } => {
                format!("{site} blocks this server ({detail}). Lorelei does not try to get around that.")
            }
            SourceError::Failed(message) => message.clone(),
        }
    }
}

fn bot_wall(response: &HttpResponse) -> bool {
    if response.status == 403 || response.status == 429 {
        return true;
    }
    if response.status == 503 {
        let head = response.text().chars().take(3000).collect::<String>().to_lowercase();
        return head.contains("just a moment") || head.contains("challenge-platform") || head.contains("cf-chl");
    }
    false
}

/// One polite GET. `Blocked` on a bot wall, `Failed` on any other error status.
async fn get_ok(h: &dyn Http, url: &str) -> Result<HttpResponse, SourceError> {
    let response = h.get(url).await.map_err(SourceError::Failed)?;
    if response.status == 403 || response.status == 429 || response.status == 503 || bot_wall(&response) {
        return Err(SourceError::blocked(site_name(url), format!("HTTP {}", response.status)));
    }
    if response.status >= 400 {
        return Err(SourceError::Failed(format!("That link answered HTTP {}.", response.status)));
    }
    Ok(response)
}

async fn get_json_ok(h: &dyn Http, url: &str) -> Result<Value, SourceError> {
    let response = get_ok(h, url).await?;
    response.json().map_err(SourceError::Failed)
}

// ---------------------------------------------------------------- detection

static FEED_HINT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(\.(rss|atom|xml)$|/(feed|rss|atom)(/|$)|/feeds?/|format=rss|feed=)").unwrap());

const ADAPTERS: &[(&str, &str, &str, &str)] = &[
    ("wikipedia", "Wikipedia", "https://en.wikipedia.org/wiki/Lorelei", "Each section becomes a chapter; infoboxes, tables and references are dropped."),
    ("substack", "Substack", "https://www.slowseeing.in/p/what-is-an-essay", "The post's own text, with its headings as chapter breaks."),
    ("gdocs", "Google Docs", "https://docs.google.com/document/d/e/2PACX-1vSn1zSNNO5is_6Wc-0V7XTCxOBuhPAu63pJ-NCUrTlqDu8KCtL5k3D3xm3JLa1kmE6-b4X9eCJahTgb/pub", "Docs published to the web, or shared with anyone who has the link."),
    ("ao3", "Archive of Our Own", "https://archiveofourown.org/works/12345", "Whole works, every chapter, from the EPUB or the work page."),
    ("royalroad", "Royal Road", "https://www.royalroad.com/fiction/21220/mother-of-learning", "Table of contents into chapters, 60 at a time."),
    ("fanfiction", "FanFiction", "https://www.fanfiction.net/s/1/1/", "Every chapter from the story's chapter list."),
    ("wattpad", "Wattpad", "https://www.wattpad.com/story/8351907", "Every part of a story, in order."),
    ("feed", "RSS or Atom feed", "https://simonwillison.net/atom/everything/", "Items become chapters, or one document each. Follow a feed to keep importing."),
    ("x", "X thread", "https://x.com/jack/status/20", "A post, or the whole thread by its author, in order."),
    ("hn", "Hacker News", "https://news.ycombinator.com/item?id=1", "The story and its top comments."),
    ("reddit", "Reddit", "https://old.reddit.com/r/programming/comments/1/", "A post and its comments."),
    ("web", "Web page", "https://example.com/article", "Anything else: read like a normal link."),
];

const BLOCKED_DEFAULT: &[(&str, &str)] = &[
    ("reddit", "HTTP 403"),
    ("ao3", "HTTP 429"),
    ("royalroad", "HTTP 403 (Cloudflare)"),
    ("fanfiction", "HTTP 403 (Cloudflare)"),
];

fn adapter(key: &str) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    ADAPTERS.iter().find(|a| a.0 == key).copied()
}

fn site_name(url: &str) -> String {
    let parsed = Url::parse(url).ok();
    let host = parsed.as_ref().and_then(|u| u.host_str()).unwrap_or("").to_lowercase();
    let path = parsed.as_ref().map(|u| u.path()).unwrap_or("");
    for (key, name, _, _) in ADAPTERS {
        if *key != "web" && host_matches(key, &host, path) {
            return name.to_string();
        }
    }
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    if host.is_empty() { "That site".to_string() } else { host }
}

fn host_matches(key: &str, host: &str, path: &str) -> bool {
    match key {
        "wikipedia" => host.ends_with("wikipedia.org") && path.contains("/wiki/"),
        "substack" => host.ends_with("substack.com") && path.contains("/p/"),
        "gdocs" => host == "docs.google.com" && path.starts_with("/document/"),
        "ao3" => host.ends_with("archiveofourown.org") && path.contains("/works/"),
        "royalroad" => host.ends_with("royalroad.com") && path.contains("/fiction/"),
        "fanfiction" => host.ends_with("fanfiction.net") && path.contains("/s/"),
        "wattpad" => host.ends_with("wattpad.com") && path.contains("/story/"),
        "x" => (host.ends_with("x.com") || host.ends_with("twitter.com")) && path.contains("/status/"),
        "hn" => host == "news.ycombinator.com" && path == "/item",
        "reddit" => host.ends_with("reddit.com") && path.contains("/comments/"),
        "feed" => FEED_HINT.is_match(path) || FEED_HINT.is_match(host),
        _ => false,
    }
}

fn normalize_url(url: &str) -> Result<String, Reply> {
    let url = url.trim();
    if url.is_empty() {
        return Err(Reply::err(400, "Paste a link first."));
    }
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://").unwrap());
    if !SCHEME.is_match(url) {
        static HOSTLIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[\w.-]+\.[a-z]{2,}(/|$)").unwrap());
        if HOSTLIKE.is_match(url) {
            return Ok(format!("https://{url}"));
        }
        return Err(Reply::err(400, "That does not look like a link."));
    }
    Ok(url.to_string())
}

fn detect(url: &str) -> Value {
    let parsed = Url::parse(url).ok();
    let host = parsed.as_ref().and_then(|u| u.host_str()).unwrap_or("").to_lowercase();
    let path = parsed.as_ref().map(|u| u.path()).unwrap_or("");
    for key in ["x", "hn", "wikipedia", "substack", "gdocs", "ao3", "royalroad", "fanfiction", "wattpad", "reddit", "feed"] {
        if host_matches(key, &host, path) {
            let (id, name, example, note) = adapter(key).unwrap();
            return json!({ "id": id, "name": name, "example": example, "note": note });
        }
    }
    // A publication on its own domain keeps Substack's /p/<slug> shape; the adapter asks its API.
    static POST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/p/[\w-]+").unwrap());
    if POST.is_match(path) {
        let (id, name, example, note) = adapter("substack").unwrap();
        return json!({ "id": id, "name": name, "example": example, "note": note });
    }
    let (id, name, example, note) = adapter("web").unwrap();
    json!({ "id": id, "name": name, "example": example, "note": note })
}

fn runtime_blocks(kit: &Kit) -> Map<String, Value> {
    kit.kv_get("sources", "blocked").and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn blocked_json(key: &str, detail: &str) -> Value {
    let name = adapter(key).map(|a| a.1).unwrap_or(key);
    json!({
        "blocked": true,
        "detail": detail,
        "message": format!("{name} blocks this server ({detail}). Lorelei does not try to get around that."),
    })
}

fn status_for(kit: &Kit, key: &str, url: &str) -> Value {
    let host = Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.to_lowercase())).unwrap_or_default();
    if key == "substack" {
        if host.ends_with("substack.com") {
            return blocked_json(key, "HTTP 403 (Cloudflare)");
        }
        return json!({
            "blocked": false,
            "detail": "substack.com addresses are blocked from this server; a publication's own domain works",
            "message": "",
        });
    }
    if let Some(runtime) = runtime_blocks(kit).get(key) {
        let detail = runtime.get("detail").and_then(|v| v.as_str()).unwrap_or("refused");
        return blocked_json(key, detail);
    }
    if let Some((_, detail)) = BLOCKED_DEFAULT.iter().find(|(k, _)| *k == key) {
        return blocked_json(key, detail);
    }
    json!({ "blocked": false, "detail": "", "message": "" })
}

fn record_blocked(kit: &Kit, key: &str, detail: &str) {
    if adapter(key).is_none() || key == "web" || key == "substack" {
        return;
    }
    let mut data = runtime_blocks(kit);
    data.insert(key.to_string(), json!({ "detail": detail.chars().take(120).collect::<String>(), "at": crate::store::now() }));
    let _ = kit.kv_set("sources", "blocked", &Value::Object(data));
}

// ---------------------------------------------------------------- HTML

const DROP_TAGS: &[&str] = &["script", "style", "nav", "footer", "header", "aside", "form", "noscript", "svg", "iframe", "figure", "button", "input", "select", "sup"];
const HEAD_TAGS: &[&str] = &["h1", "h2", "h3", "h4"];

#[derive(Clone, Copy, Default)]
struct DropExtra<'a> {
    classes: &'a [&'a str],
    tags: &'a [&'a str],
}

fn dropped(el: &scraper::ElementRef<'_>, extra: &DropExtra<'_>) -> bool {
    let name = el.value().name();
    if DROP_TAGS.contains(&name) || extra.tags.contains(&name) {
        return true;
    }
    el.value().classes().any(|c| extra.classes.contains(&c))
}

fn collect_text(node: &ego_tree::NodeRef<'_, scraper::Node>, extra: &DropExtra<'_>, br_breaks: bool, out: &mut Vec<String>) {
    for child in node.children() {
        match child.value() {
            scraper::Node::Text(t) => out.push(t.text.to_string()),
            scraper::Node::Element(el) => {
                let elref = scraper::ElementRef::wrap(child).expect("element");
                if dropped(&elref, extra) {
                    continue;
                }
                if el.name() == "br" {
                    if br_breaks {
                        out.push("\n".to_string());
                    }
                    continue;
                }
                collect_text(&child, extra, br_breaks, out);
            }
            _ => {}
        }
    }
}

fn element_text(el: &scraper::ElementRef<'_>, extra: &DropExtra<'_>) -> String {
    let mut parts = Vec::new();
    collect_text(el, extra, false, &mut parts);
    polish(&parts.join(""))
}

fn html_text(raw: &str) -> String {
    let soup = scraper::Html::parse_fragment(raw);
    soup.root_element().text().collect::<Vec<_>>().join("\n")
}

fn walk_blocks(
    node: &ego_tree::NodeRef<'_, scraper::Node>,
    extra: &DropExtra<'_>,
    inside_quote_or_list: bool,
    out: &mut Vec<Block>,
) {
    for child in node.children() {
        let scraper::Node::Element(el) = child.value() else { continue };
        let elref = scraper::ElementRef::wrap(child).expect("element");
        if dropped(&elref, extra) {
            continue;
        }
        let name = el.name();
        let kind = if HEAD_TAGS.contains(&name) {
            Some(BlockKind::H)
        } else if name == "blockquote" {
            Some(BlockKind::Q)
        } else if name == "pre" || name == "p" || name == "li" {
            Some(BlockKind::P)
        } else {
            None
        };
        if let Some(kind) = kind {
            let skip_nested = (name == "p" && inside_quote_or_list) || (name == "li" && inside_quote_or_list);
            if !skip_nested {
                let text = element_text(&elref, extra);
                if text.chars().count() >= 2 {
                    let block = match kind {
                        BlockKind::H => Block::h(text),
                        BlockKind::Q => Block::q(text),
                        _ if name == "pre" => Block::p(text).skipped(),
                        _ => Block::p(text),
                    };
                    out.push(block);
                }
            }
        }
        let child_inside = inside_quote_or_list || name == "blockquote" || name == "li";
        walk_blocks(&child, extra, child_inside, out);
    }
}

fn blocks_from_html(raw: &str, extra: DropExtra<'_>) -> Vec<Block> {
    let soup = scraper::Html::parse_fragment(raw);
    let mut out = Vec::new();
    walk_blocks(&soup.tree.root(), &extra, false, &mut out);
    out
}

fn paragraphs(text: &str) -> Vec<Block> {
    static SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*\n").unwrap());
    SPLIT.split(text).map(clean).filter(|p| !p.is_empty()).map(Block::p).collect()
}

fn html_blocks(raw: &str) -> Vec<Block> {
    if raw.is_empty() {
        return Vec::new();
    }
    let blocks = blocks_from_html(raw, DropExtra::default());
    if blocks.iter().any(|b| b.kind != BlockKind::H) {
        return blocks;
    }
    paragraphs(&html_text(raw))
}

static IPA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]{0,120}[ːəɪʊʁɐɛɔæʃʒθðŋ][^\]]{0,120}\]").unwrap());
static SLASH_IPA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/[^/()]{0,80}[ːəɪʊʁɐɛɔæʃʒθðŋˈˌ][^/()]{0,80}/").unwrap());
static PAREN_IPA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\([^()]{0,240}(?:pronounced|[ːəɪʊʁɐɛɔæʃʒθðŋ])[^()]{0,240}\)").unwrap());
static EMPTY_PARENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(\s*[;,]?\s*\)").unwrap());
static SPACE_PUNCT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+([,.;:!?)\]])").unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}").unwrap());

/// Strip pronunciation clutter and the stray spaces that inline tags leave before punctuation.
fn polish(text: &str) -> String {
    let mut t = clean(text);
    t = PAREN_IPA.replace_all(&t, "").to_string();
    t = SLASH_IPA.replace_all(&t, "").to_string();
    t = IPA.replace_all(&t, "").to_string();
    t = EMPTY_PARENS.replace_all(&t, "").to_string();
    t = SPACE_PUNCT.replace_all(&t, "$1").to_string();
    t = t.replace("( ", "(").replace(" )", ")");
    SPACES.replace_all(&t, " ").trim().to_string()
}

fn is_head(block: &Block) -> bool {
    block.kind != BlockKind::H
}

/// Split at headings that already have body text under them (h1/h2/h3).
pub fn split_chapters(blocks: &[Block], title: &str) -> Vec<Chapter> {
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut cur = Chapter::new(title, Vec::new());
    for b in blocks {
        if b.kind == BlockKind::H && cur.blocks.iter().any(is_head) {
            chapters.push(cur);
            cur = Chapter::new(b.text.chars().take(90).collect::<String>(), vec![b.clone()]);
        } else if b.kind == BlockKind::H && cur.blocks.is_empty() {
            cur = Chapter::new(b.text.chars().take(90).collect::<String>(), vec![b.clone()]);
        } else {
            cur.blocks.push(b.clone());
        }
    }
    if !cur.blocks.is_empty() {
        chapters.push(cur);
    }
    let filtered: Vec<Chapter> = chapters.iter().filter(|c| c.blocks.iter().any(is_head)).cloned().collect();
    if filtered.is_empty() { chapters } else { filtered }
}

pub struct Import {
    pub doc: Doc,
    pub extra: Value,
    pub more_docs: Vec<Doc>,
}

fn import_of(doc: Doc, kind: &str, url: &str, chapters: usize) -> Import {
    Import { doc, extra: json!({ "sources": { "kind": kind, "url": url, "chapters": chapters } }), more_docs: Vec::new() }
}

// ---------------------------------------------------------------- Wikipedia

static WIKI_JUNK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(references|external links|see also|further reading|notes|footnotes|sources|bibliography|citations|works cited|gallery|explanatory notes)\b").unwrap()
});

const WIKI_DROP: DropExtra<'static> = DropExtra {
    classes: &[
        "mw-editsection", "navbox", "vertical-navbox", "sidebar", "metadata", "ambox", "hatnote", "thumb", "gallery", "reflist",
        "mw-references-wrap", "printfooter", "mw-jump-link",
    ],
    tags: &["table"],
};

fn collect_elements<'a>(node: &ego_tree::NodeRef<'a, scraper::Node>, extra: &DropExtra<'_>, out: &mut Vec<scraper::ElementRef<'a>>) {
    for child in node.children() {
        let scraper::Node::Element(el) = child.value() else { continue };
        let elref = scraper::ElementRef::wrap(child).expect("element");
        if dropped(&elref, extra) {
            continue;
        }
        let name = el.name();
        if HEAD_TAGS.contains(&name) || matches!(name, "p" | "ul" | "ol" | "dl" | "blockquote") {
            out.push(elref);
        }
        collect_elements(&child, extra, out);
    }
}

pub fn fetch_wikipedia<'a>(h: &'a dyn Http, url: &'a str) -> BoxFuture<'a, Result<Import, SourceError>> {
    let url = url.to_string();
    Box::pin(async move {
        let parsed = Url::parse(&url).map_err(|_| SourceError::Failed("That Wikipedia link has no article name.".to_string()))?;
        static WIKI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/wiki/(.+)$").unwrap());
        let caps = WIKI.captures(parsed.path()).ok_or_else(|| SourceError::Failed("That Wikipedia link has no article name.".to_string()))?;
        let page_title = percent_decode(&caps[1]).replace('_', " ");
        let host = parsed.host_str().unwrap_or("en.wikipedia.org");
        let api = format!("https://{host}/api/rest_v1/page/html/{}", quote_component(&page_title.replace(' ', "_")));
        let response = get_ok(h, &api).await?;
        let html = String::from_utf8_lossy(&response.body).into_owned();
        let soup = scraper::Html::parse_document(&html);
        let mut elements = Vec::new();
        collect_elements(&soup.tree.root(), &WIKI_DROP, &mut elements);

        let mut chapters: Vec<Chapter> = Vec::new();
        let mut cur = Chapter::new(&page_title, Vec::new());
        let mut skipping = false;
        for el in elements {
            let name = el.value().name();
            if HEAD_TAGS.contains(&name) {
                let head = element_text(&el, &WIKI_DROP);
                if head.is_empty() {
                    continue;
                }
                if WIKI_JUNK.is_match(&head) {
                    skipping = true;
                    continue;
                }
                skipping = false;
                if !cur.blocks.is_empty() {
                    chapters.push(cur);
                }
                cur = Chapter::new(head.chars().take(90).collect::<String>(), vec![Block::h(head)]);
                continue;
            }
            if skipping {
                continue;
            }
            if name == "ul" || name == "ol" {
                for li in el.children().filter_map(|c| scraper::ElementRef::wrap(c)).filter(|e| e.value().name() == "li") {
                    let txt = element_text(&li, &WIKI_DROP);
                    if txt.chars().count() > 1 {
                        cur.blocks.push(Block::p(txt));
                    }
                }
                continue;
            }
            if name == "dl" {
                for d in el.children().filter_map(|c| scraper::ElementRef::wrap(c)).filter(|e| matches!(e.value().name(), "dt" | "dd")) {
                    let txt = element_text(&d, &WIKI_DROP);
                    if txt.chars().count() > 1 {
                        let kind = if d.value().name() == "dt" { BlockKind::H } else { BlockKind::P };
                        cur.blocks.push(Block::new(kind, txt));
                    }
                }
                continue;
            }
            let txt = element_text(&el, &WIKI_DROP);
            if txt.chars().count() > 1 {
                let kind = if name == "blockquote" { BlockKind::Q } else { BlockKind::P };
                cur.blocks.push(Block::new(kind, txt));
            }
        }
        if !cur.blocks.is_empty() {
            chapters.push(cur);
        }
        let chapters: Vec<Chapter> = chapters.into_iter().filter(|c| c.blocks.iter().any(is_head)).collect();
        if chapters.is_empty() {
            return Err(SourceError::Failed("That article has no readable sections.".to_string()));
        }
        let mut chapters = chapters;
        if chapters[0].title.is_empty() {
            chapters[0].title = page_title.clone();
        }
        let count = chapters.len();
        let mut doc = Doc::new(page_title, DocKind::Url, chapters);
        doc.author = "Wikipedia".to_string();
        doc.source = url.clone();
        Ok(import_of(doc, "wikipedia", &url, count))
    })
}

// ---------------------------------------------------------------- Substack

const SUBSTACK_DROP: DropExtra<'static> = DropExtra {
    classes: &["subscription-widget-wrap", "captioned-image-container", "button", "poll-embed", "digest-post-embed", "share-dialog"],
    tags: &[],
};

pub fn fetch_substack<'a>(h: &'a dyn Http, url: &'a str) -> BoxFuture<'a, Result<Import, SourceError>> {
    let url = url.to_string();
    Box::pin(async move {
        let parsed = Url::parse(&url).map_err(|_| SourceError::Failed("That Substack link is not a post.".to_string()))?;
        static POST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/p/([^/?#]+)").unwrap());
        let slug = POST.captures(parsed.path()).map(|c| c[1].to_string()).ok_or_else(|| SourceError::Failed("That Substack link is not a post.".to_string()))?;
        let host = parsed.host_str().ok_or_else(|| SourceError::Failed("That Substack link has no host.".to_string()))?.to_string();
        let api = |host: &str| format!("https://{host}/api/v1/posts/{}", quote_component(&slug));
        let mut data = Value::Null;
        if let Ok(response) = h.get(&api(&host)).await {
            if response.status == 200 {
                data = response.json().unwrap_or(Value::Null);
            }
        }
        let mut body_html = data.get("body_html").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if body_html.is_empty() {
            let page = get_ok(h, &url).await?;
            let final_host = Url::parse(&page.url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| host.clone());
            if final_host != host {
                if let Ok(response) = h.get(&api(&final_host)).await {
                    if response.status == 200 {
                        data = response.json().unwrap_or(Value::Null);
                        body_html = data.get("body_html").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    }
                }
            }
            if body_html.is_empty() {
                let html = page.text();
                let soup = scraper::Html::parse_document(&html);
                let article = scraper::Selector::parse("article").ok().and_then(|s| soup.select(&s).next());
                let box_el = article.or_else(|| scraper::Selector::parse("body").ok().and_then(|s| soup.select(&s).next()));
                let Some(box_el) = box_el else { return Err(SourceError::Failed("That post has no readable text.".to_string())) };
                let title = og_title(&soup).unwrap_or_else(|| {
                    scraper::Selector::parse("title").ok().and_then(|s| soup.select(&s).next()).map(|e| clean(&e.text().collect::<String>())).unwrap_or_else(|| slug.replace('-', " "))
                });
                let author = meta_author(&soup).unwrap_or_else(|| host.clone());
                let blocks = blocks_from_element(&box_el, SUBSTACK_DROP);
                if !blocks.iter().any(is_head) {
                    return Err(SourceError::Failed("That post has no readable text.".to_string()));
                }
                let chapters = split_chapters(&blocks, &title);
                let count = chapters.len();
                let mut doc = Doc::new(title.clone(), DocKind::Url, chapters);
                doc.author = author;
                doc.source = url.clone();
                return Ok(import_of(doc, "substack", &url, count));
            }
        }
        let title = clean(data.get("title").and_then(|v| v.as_str()).unwrap_or(&slug.replace('-', " ")));
        let mut author = String::new();
        if let Some(byline) = data.get("publishedBylines").and_then(|b| b.as_array()).and_then(|b| b.first()) {
            author = clean(byline.get("name").and_then(|v| v.as_str()).unwrap_or(""));
        }
        if author.is_empty() {
            author = host.strip_prefix("www.").unwrap_or(&host).to_string();
        }
        let mut blocks: Vec<Block> = Vec::new();
        let subtitle = clean(data.get("subtitle").and_then(|v| v.as_str()).unwrap_or(""));
        if !subtitle.is_empty() {
            blocks.push(Block::q(subtitle));
        }
        if let Some(date) = iso_date(data.get("post_date")) {
            blocks.push(Block::p(format!("Published {date}")).skipped());
        }
        blocks.extend(blocks_from_html(&body_html, SUBSTACK_DROP));
        if !blocks.iter().any(is_head) {
            return Err(SourceError::Failed("That post has no readable text.".to_string()));
        }
        let chapters = split_chapters(&blocks, &title);
        let count = chapters.len();
        let mut doc = Doc::new(title, DocKind::Url, chapters);
        doc.author = author;
        doc.source = url.clone();
        Ok(import_of(doc, "substack", &url, count))
    })
}

fn og_title(soup: &scraper::Html) -> Option<String> {
    let sel = scraper::Selector::parse(r#"meta[property="og:title"]"#).ok()?;
    soup.select(&sel).next().and_then(|e| e.value().attr("content")).map(clean).filter(|t| !t.is_empty())
}

fn meta_author(soup: &scraper::Html) -> Option<String> {
    let sel = scraper::Selector::parse(r#"meta[name="author"]"#).ok()?;
    soup.select(&sel).next().and_then(|e| e.value().attr("content")).map(clean).filter(|t| !t.is_empty())
}

fn blocks_from_element(el: &scraper::ElementRef<'_>, extra: DropExtra<'_>) -> Vec<Block> {
    let mut out = Vec::new();
    walk_blocks(el, &extra, false, &mut out);
    out
}

fn iso_date(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.len() < 10 {
        return None;
    }
    let date = &text[..10];
    let mut parts = date.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: usize = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    let months = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let month = months.get(m.checked_sub(1)?)?;
    Some(format!("{d:02} {month} {y}"))
}

// ---------------------------------------------------------------- Google Docs

pub fn fetch_gdocs<'a>(h: &'a dyn Http, url: &'a str) -> BoxFuture<'a, Result<Import, SourceError>> {
    let url = url.to_string();
    Box::pin(async move {
        let parsed = Url::parse(&url).map_err(|_| SourceError::Failed("That Google Docs link has no document id.".to_string()))?;
        static PUBLISHED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/document/d/e/([\w-]+)").unwrap());
        static SHARED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/document/d/([\w-]+)").unwrap());
        let published = PUBLISHED.captures(parsed.path()).map(|c| c[1].to_string());
        let shared = SHARED.captures(parsed.path()).map(|c| c[1].to_string());
        if published.is_none() && shared.is_none() {
            return Err(SourceError::Failed("That Google Docs link has no document id.".to_string()));
        }
        let mut title = "Google Doc".to_string();
        let (html, blocks) = if let Some(id) = published {
            let response = get_ok(h, &format!("https://docs.google.com/document/d/e/{id}/pub")).await?;
            let soup = scraper::Html::parse_document(&response.text());
            let contents = scraper::Selector::parse("#contents").ok().and_then(|s| soup.select(&s).next());
            let body = scraper::Selector::parse("body").ok().and_then(|s| soup.select(&s).next());
            let Some(box_el) = contents.or(body) else {
                return Err(SourceError::Failed("That published Doc has no readable text.".to_string()));
            };
            if let Some(head) = scraper::Selector::parse(".title, p.title").ok().and_then(|s| box_el.select(&s).next()) {
                let t = clean(&head.text().collect::<String>());
                if !t.is_empty() {
                    title = t;
                }
            }
            let blocks = blocks_from_element(&box_el, DropExtra { classes: &["title"], tags: &[] });
            (response.text(), blocks)
        } else {
            let id = shared.unwrap();
            let response = h.get(&format!("https://docs.google.com/document/d/{id}/export?format=html")).await.map_err(SourceError::Failed)?;
            if matches!(response.status, 401 | 403 | 404) || response.url.contains("accounts.google.com") {
                return Err(SourceError::Failed(
                    "That Google Doc is not shared publicly. Set it to anyone with the link, or publish it to the web, and try again.".to_string(),
                ));
            }
            if response.status >= 400 {
                return Err(SourceError::Failed(format!("That link answered HTTP {}.", response.status)));
            }
            let html = response.text();
            let soup = scraper::Html::parse_document(&html);
            if let Some(t) = scraper::Selector::parse("title").ok().and_then(|s| soup.select(&s).next()) {
                let t = clean(&t.text().collect::<String>());
                if !t.is_empty() {
                    title = t;
                }
            }
            let body = scraper::Selector::parse("body").ok().and_then(|s| soup.select(&s).next());
            let blocks = body.as_ref().map(|b| blocks_from_element(b, DropExtra { classes: &["title"], tags: &[] })).unwrap_or_default();
            (html, blocks)
        };
        let _ = html;
        if !blocks.iter().any(is_head) {
            return Err(SourceError::Failed("That Google Doc has no readable text.".to_string()));
        }
        let chapters = split_chapters(&blocks, &title);
        let count = chapters.len();
        let mut doc = Doc::new(title, DocKind::Url, chapters);
        doc.author = "Google Docs".to_string();
        doc.source = url.clone();
        Ok(import_of(doc, "gdocs", &url, count))
    })
}

// ---------------------------------------------------------------- web novels

fn chapter_limit(opts: &Value) -> usize {
    let n = opts.get("chapters").and_then(|v| v.as_i64()).unwrap_or(0);
    if n <= 0 {
        MAX_CHAPTERS
    } else {
        (n as usize).min(MAX_CHAPTERS)
    }
}

pub fn fetch_wattpad<'a>(h: &'a dyn Http, url: &'a str, opts: &'a Value) -> BoxFuture<'a, Result<Import, SourceError>> {
    let url = url.to_string();
    let limit = chapter_limit(opts);
    Box::pin(async move { novel_import(h, &url, "wattpad", limit).await })
}

async fn novel_import(h: &dyn Http, url: &str, kind: &str, limit: usize) -> Result<Import, SourceError> {
    let (toc, title, author) = toc(h, kind, url).await?;
    if toc.is_empty() {
        return Err(SourceError::Failed("No chapter list was found on that page.".to_string()));
    }
    let take: Vec<Value> = toc.iter().take(limit).cloned().collect();
    let chapters = read_chapters(h, kind, &take).await?;
    if chapters.is_empty() {
        return Err(SourceError::Failed("Those chapters had no readable text.".to_string()));
    }
    let extra = json!({ "sources": {
        "kind": "webnovel", "adapter": kind, "url": url, "title": title,
        "toc": toc.iter().take(400).cloned().collect::<Vec<_>>(), "next": take.len(), "total": toc.len(),
    }});
    let mut doc = Doc::new(title, DocKind::Url, chapters);
    doc.author = author;
    doc.source = url.to_string();
    Ok(Import { doc, extra, more_docs: Vec::new() })
}

async fn toc(h: &dyn Http, kind: &str, url: &str) -> Result<(Vec<Value>, String, String), SourceError> {
    if kind == "wattpad" {
        let parsed = Url::parse(url).map_err(|_| SourceError::Failed("That Wattpad link has no story id.".to_string()))?;
        static STORY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/story/(\d+)").unwrap());
        let id = STORY.captures(parsed.path()).map(|c| c[1].to_string()).ok_or_else(|| SourceError::Failed("That Wattpad link has no story id.".to_string()))?;
        let data = get_json_ok(h, &format!("https://www.wattpad.com/api/v3/stories/{id}")).await?;
        let title = clean(data.get("title").and_then(|v| v.as_str()).unwrap_or("Wattpad story"));
        let author = clean(data.get("user").and_then(|u| u.get("name")).and_then(|v| v.as_str()).unwrap_or(""));
        let parts = data.get("parts").and_then(|p| p.as_array()).cloned().unwrap_or_default();
        let toc: Vec<Value> = parts
            .iter()
            .enumerate()
            .map(|(i, p)| {
                json!({
                    "title": clean(p.get("title").and_then(|v| v.as_str()).unwrap_or(&format!("Part {}", i + 1))),
                    "url": p.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                    "id": p.get("id").map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_default(),
                })
            })
            .take(400)
            .collect();
        return Ok((toc, title, author));
    }
    let response = get_ok(h, url).await?;
    let soup = scraper::Html::parse_document(&response.text());
    let mut out: Vec<Value> = Vec::new();
    let (title, author) = if kind == "royalroad" {
        let title = first_text(&soup, "h1").unwrap_or_else(|| "Royal Road story".to_string());
        let author = first_text(&soup, "h4 a").unwrap_or_default();
        if let Ok(sel) = scraper::Selector::parse("table#chapters a[href*='/fiction/']") {
            for a in soup.select(&sel) {
                let href = a.value().attr("href").unwrap_or("");
                let text = clean(&a.text().collect::<String>());
                if !href.is_empty() && !text.is_empty() {
                    out.push(json!({ "title": text, "url": if href.starts_with("http") { href.to_string() } else { format!("https://www.royalroad.com{href}") } }));
                }
            }
        }
        (title, author)
    } else if kind == "fanfiction" {
        let title = first_text(&soup, "#profile_top b").unwrap_or_else(|| "FanFiction story".to_string());
        let author = first_text(&soup, "#profile_top a").unwrap_or_default();
        static SID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/s/(\d+)").unwrap());
        let sid = Url::parse(url).ok().and_then(|u| SID.captures(u.path()).map(|c| c[1].to_string())).unwrap_or_default();
        if let Ok(sel) = scraper::Selector::parse("#chap_select option") {
            for opt in soup.select(&sel) {
                let n = opt.value().attr("value").unwrap_or("").trim();
                if !sid.is_empty() && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
                    let text = clean(&opt.text().collect::<String>());
                    out.push(json!({ "title": if text.is_empty() { format!("Chapter {n}") } else { text }, "url": format!("https://www.fanfiction.net/s/{sid}/{n}/") }));
                }
            }
        }
        (title, author)
    } else {
        ("Story".to_string(), String::new())
    };
    out.truncate(400);
    Ok((out, title, author))
}

fn first_text(soup: &scraper::Html, selector: &str) -> Option<String> {
    let sel = scraper::Selector::parse(selector).ok()?;
    soup.select(&sel).next().map(|e| clean(&e.text().collect::<String>())).filter(|t| !t.is_empty())
}

async fn read_chapters(h: &dyn Http, kind: &str, toc: &[Value]) -> Result<Vec<Chapter>, SourceError> {
    let mut chapters = Vec::new();
    for (i, item) in toc.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(CHAPTER_PAUSE).await;
        }
        let blocks = match chapter_blocks(h, kind, item).await {
            Ok(blocks) => blocks,
            Err(e @ SourceError::Blocked { .. }) => return Err(e),
            Err(SourceError::Failed(_)) => continue,
        };
        if blocks.iter().any(is_head) {
            let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("Chapter");
            let mut all = vec![Block::h(title)];
            all.extend(blocks);
            chapters.push(Chapter::new(title, all));
        }
    }
    Ok(chapters)
}

async fn chapter_blocks(h: &dyn Http, kind: &str, item: &Value) -> Result<Vec<Block>, SourceError> {
    if kind == "wattpad" {
        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if id.is_empty() {
            return Ok(Vec::new());
        }
        let response = get_ok(h, &format!("https://www.wattpad.com/apiv2/storytext?id={}", quote_component(id))).await?;
        return Ok(blocks_from_html(&response.text(), DropExtra::default()));
    }
    let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
    if url.is_empty() {
        return Ok(Vec::new());
    }
    let response = get_ok(h, url).await?;
    let soup = scraper::Html::parse_document(&response.text());
    let selector = match kind {
        "royalroad" => ".chapter-content",
        "fanfiction" => "#storytext",
        _ => "article, main, .chapter-content, #content",
    };
    let Some(box_el) = scraper::Selector::parse(selector).ok().and_then(|s| soup.select(&s).next()) else {
        return Ok(Vec::new());
    };
    Ok(blocks_from_element(&box_el, DropExtra::default()))
}

pub fn fetch_more<'a>(h: &'a dyn Http, _url: &'a str, toc: &'a [Value], start: usize, count: usize, kind: &'a str) -> BoxFuture<'a, Result<(Vec<Chapter>, usize), SourceError>> {
    let part: Vec<Value> = toc.iter().skip(start).take(count).cloned().collect();
    Box::pin(async move {
        let chapters = read_chapters(h, kind, &part).await?;
        Ok((chapters, part.len()))
    })
}

// ---------------------------------------------------------------- feeds

#[derive(Debug, Clone, Default)]
pub struct FeedItem {
    pub title: String,
    pub link: String,
    pub ts: f64,
    pub html: String,
    pub summary: String,
    pub author: String,
}

#[derive(Debug, Clone, Default)]
pub struct Feed {
    pub title: String,
    pub items: Vec<FeedItem>,
}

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
        out.trim().to_string()
    }
}

fn parse_xml(raw: &[u8]) -> Result<Node, String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(raw);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<Node> = Vec::new();
    let mut root: Option<Node> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => stack.push(Node { name: local_name(&e), attrs: attrs(&e), text: String::new(), children: Vec::new() }),
            Ok(Event::Empty(e)) => {
                let node = Node { name: local_name(&e), attrs: attrs(&e), text: String::new(), children: Vec::new() };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::Text(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&text_of(&t));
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
            Err(_) => return Err("That feed is not valid XML.".to_string()),
            _ => {}
        }
    }
    root.ok_or_else(|| "That feed is not valid XML.".to_string())
}

fn local_name(e: &quick_xml::events::BytesStart<'_>) -> String {
    String::from_utf8_lossy(e.name().local_name().as_ref()).to_string()
}

fn attrs(e: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    e.attributes()
        .flatten()
        .map(|a| {
            (
                String::from_utf8_lossy(a.key.local_name().as_ref()).to_string(),
                a.unescape_value().map(|v| v.into_owned()).unwrap_or_default(),
            )
        })
        .collect()
}

fn text_of(t: &quick_xml::events::BytesText<'_>) -> String {
    match t.decode() {
        Ok(cow) => quick_xml::escape::unescape(&cow).map(|c| c.into_owned()).unwrap_or_else(|_| cow.into_owned()),
        Err(_) => String::new(),
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// `{'title', 'items'}` for RSS 2.0 and Atom, newest first.
pub fn parse_feed(raw: &[u8]) -> Result<Feed, String> {
    let root = parse_xml(raw)?;
    if root.name == "feed" {
        let title = root.child("title").map(|n| clean(&n.all_text())).unwrap_or_else(|| "Feed".to_string());
        let mut items = Vec::new();
        for e in root.children_named("entry") {
            let mut link = String::new();
            for l in e.children_named("link") {
                if l.attr("rel").is_empty() || l.attr("rel") == "alternate" {
                    link = l.attr("href");
                    break;
                }
            }
            if link.is_empty() {
                link = e.child("id").map(|n| n.all_text()).unwrap_or_default();
            }
            let body = e.child("content").map(|n| n.all_text()).or_else(|| e.child("summary").map(|n| n.all_text())).unwrap_or_default();
            let raw_title = clean(&e.child("title").map(|n| n.all_text()).unwrap_or_default());
            items.push(FeedItem {
                title: if raw_title.is_empty() { "Untitled".to_string() } else { raw_title },
                link,
                ts: parse_timestamp(
                    &e.child("published").map(|n| n.all_text()).or_else(|| e.child("updated").map(|n| n.all_text())).unwrap_or_default(),
                ),
                html: body,
                summary: clean(&e.child("summary").map(|n| n.all_text()).unwrap_or_default()),
                author: clean(&e.child("author").and_then(|a| a.child("name")).map(|n| n.all_text()).unwrap_or_default()),
            });
        }
        items.sort_by(|a, b| b.ts.partial_cmp(&a.ts).unwrap_or(std::cmp::Ordering::Equal));
        return Ok(Feed { title: clean(&title), items });
    }
    let channel = if root.name == "channel" { Some(&root) } else { root.child("channel") };
    let Some(ch) = channel else {
        if root.name == "rss" {
            return Err("That feed has no channel.".to_string());
        }
        return Err("That page is not an RSS or Atom feed.".to_string());
    };
    let title = ch.child("title").map(|n| clean(&n.all_text())).unwrap_or_else(|| "Feed".to_string());
    let mut items = Vec::new();
    for it in ch.children_named("item") {
        let body = it
            .child("encoded")
            .map(|n| n.all_text())
            .or_else(|| it.child("description").map(|n| n.all_text()))
            .unwrap_or_default();
        let raw_title = clean(&it.child("title").map(|n| n.all_text()).unwrap_or_default());
        items.push(FeedItem {
            title: if raw_title.is_empty() { "Untitled".to_string() } else { raw_title },
            link: it.child("link").map(|n| n.all_text()).unwrap_or_default(),
            ts: parse_timestamp(
                &it.child("pubDate").map(|n| n.all_text()).or_else(|| it.child("date").map(|n| n.all_text())).unwrap_or_default(),
            ),
            html: body,
            summary: clean(&it.child("description").map(|n| n.all_text()).unwrap_or_default()),
            author: clean(&it.child("author").map(|n| n.all_text()).unwrap_or_default()),
        });
    }
    items.sort_by(|a, b| b.ts.partial_cmp(&a.ts).unwrap_or(std::cmp::Ordering::Equal));
    Ok(Feed { title: clean(&title), items })
}

fn feed_blocks(item: &FeedItem) -> Vec<Block> {
    if !item.html.is_empty() {
        let blocks = blocks_from_html(&item.html, DropExtra::default());
        if blocks.iter().any(is_head) {
            return blocks;
        }
    }
    if !item.summary.is_empty() {
        return paragraphs(&item.summary);
    }
    vec![Block::p(if item.title.is_empty() { "Untitled" } else { &item.title })]
}

fn feed_item_doc(item: &FeedItem, feed_title: &str, feed_url: &str) -> Doc {
    let mut blocks = feed_blocks(item);
    if !item.link.is_empty() {
        blocks.insert(0, Block::p(item.link.clone()).skipped());
    }
    let title = if item.title.is_empty() { "Untitled".to_string() } else { item.title.clone() };
    let mut doc = Doc::new(title.clone(), DocKind::Url, vec![Chapter::new(title, blocks)]);
    doc.author = if item.author.is_empty() { feed_title.to_string() } else { item.author.clone() };
    doc.source = if item.link.is_empty() { feed_url.to_string() } else { item.link.clone() };
    doc
}

pub fn fetch_feed<'a>(h: &'a dyn Http, url: &'a str, opts: &'a Value) -> BoxFuture<'a, Result<Import, SourceError>> {
    let url = url.to_string();
    let opts = opts.clone();
    Box::pin(async move {
        let response = get_ok(h, &url).await?;
        let feed = parse_feed(&response.body).map_err(SourceError::Failed)?;
        if feed.items.is_empty() {
            return Err(SourceError::Failed("That feed has no items yet.".to_string()));
        }
        let n = opts.get("chapters").and_then(|v| v.as_i64()).unwrap_or(0);
        let n = if n <= 0 { DEFAULT_FEED_ITEMS } else { (n as usize).min(MAX_CHAPTERS) };
        let items: Vec<FeedItem> = feed.items.iter().take(n).cloned().collect();
        let mode = if opts.get("mode").and_then(|v| v.as_str()) == Some("items") { "items" } else { "digest" };
        let extra = json!({ "sources": { "kind": "feed", "url": url, "mode": mode, "items": items.len() } });
        if mode == "items" {
            let mut docs: Vec<Doc> = items.iter().map(|it| feed_item_doc(it, &feed.title, &url)).collect();
            let first = docs.remove(0);
            return Ok(Import { doc: first, extra, more_docs: docs });
        }
        let chapters: Vec<Chapter> = items.iter().map(|it| Chapter::new(it.title.clone(), feed_blocks(it))).collect();
        let mut doc = Doc::new(feed.title.clone(), DocKind::Url, chapters);
        doc.author = feed.title.clone();
        doc.source = url.clone();
        Ok(Import { doc, extra, more_docs: Vec::new() })
    })
}

// ---------------------------------------------------------------- X

fn parent_id(t: &Value) -> String {
    if let Some(pid) = t.get("replying_to_status").and_then(|v| v.as_str()) {
        if !pid.is_empty() {
            return pid.to_string();
        }
    }
    if let Some(parent) = t.get("replying_to").and_then(|v| v.as_object()) {
        if let Some(id) = parent.get("status").or_else(|| parent.get("id")) {
            return match id {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
        }
    }
    String::new()
}

fn post_blocks(t: &Value) -> Vec<Block> {
    let mut out = Vec::new();
    let text = t.get("text").and_then(|v| v.as_str()).unwrap_or("");
    out.extend(paragraphs(text));
    if let Some(blocks) = t.get("article").and_then(|a| a.get("content")).and_then(|c| c.get("blocks")).and_then(|b| b.as_array()) {
        for blk in blocks {
            if let Some(text) = blk.get("text").and_then(|v| v.as_str()) {
                if !text.is_empty() {
                    out.push(Block::p(clean(text)));
                }
            }
        }
    }
    out
}

pub fn fetch_x<'a>(h: &'a dyn Http, url: &'a str) -> BoxFuture<'a, Result<Import, SourceError>> {
    let url = url.to_string();
    Box::pin(async move {
        let parsed = Url::parse(&url).map_err(|_| SourceError::Failed("That X link has no post id.".to_string()))?;
        static STATUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/status/(\d+)").unwrap());
        let id = STATUS.captures(parsed.path()).map(|c| c[1].to_string()).ok_or_else(|| SourceError::Failed("That X link has no post id.".to_string()))?;
        let data = get_json_ok(h, &format!("https://api.fxtwitter.com/2/status/{id}")).await?;
        let status = data.get("status").cloned().unwrap_or(Value::Null);
        if status.is_null() {
            return Err(SourceError::Failed("That post is not available.".to_string()));
        }
        let author = status.get("author").and_then(|a| a.get("screen_name")).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let name = status.get("author").and_then(|a| a.get("name")).and_then(|v| v.as_str()).unwrap_or(&author).to_string();
        let mut posts: Vec<Value> = data
            .get("thread")
            .and_then(|t| t.as_array())
            .map(|t| t.iter().filter(|p| p.is_object()).cloned().collect())
            .unwrap_or_default();
        if !posts.is_empty() {
            posts.retain(|p| p.get("author").and_then(|a| a.get("screen_name")).and_then(|v| v.as_str()) == Some(author.as_str()));
        } else {
            posts = vec![status.clone()];
            let mut seen = std::collections::HashSet::new();
            seen.insert(status.get("id").map(|v| v.to_string()).unwrap_or_default());
            let mut cur = status.clone();
            while posts.len() < 50 {
                let pid = parent_id(&cur);
                if pid.is_empty() || seen.contains(&pid) {
                    break;
                }
                let Ok(parent) = get_json_ok(h, &format!("https://api.fxtwitter.com/2/status/{pid}")).await else { break };
                let parent = parent.get("status").cloned().unwrap_or(Value::Null);
                if parent.get("author").and_then(|a| a.get("screen_name")).and_then(|v| v.as_str()) != Some(author.as_str()) {
                    break;
                }
                seen.insert(pid);
                posts.push(parent.clone());
                cur = parent;
            }
            posts.reverse();
        }
        let mut uniq: HashMap<String, Value> = HashMap::new();
        for p in posts {
            let key = p.get("id").map(|v| v.to_string()).unwrap_or_else(|| uniq.len().to_string());
            uniq.insert(key, p);
        }
        let mut posts: Vec<Value> = uniq.into_values().collect();
        posts.sort_by(|a, b| {
            let ta = a.get("created_timestamp").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let tb = b.get("created_timestamp").and_then(|v| v.as_f64()).unwrap_or(0.0);
            ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut chapters = Vec::new();
        for (i, p) in posts.iter().enumerate() {
            let blocks = post_blocks(p);
            if blocks.is_empty() {
                continue;
            }
            let title = if posts.len() > 1 { format!("Post {}", i + 1) } else { format!("Post by {name}") };
            chapters.push(Chapter::new(title, blocks));
        }
        if chapters.is_empty() {
            return Err(SourceError::Failed("That post has no text to read.".to_string()));
        }
        let first = posts.first().and_then(|p| p.get("text")).and_then(|v| v.as_str()).unwrap_or("").trim().split('\n').next().unwrap_or("").to_string();
        let title = if posts.len() > 1 {
            if first.is_empty() { format!("Thread by {name}") } else { format!("{} · thread by {name}", first.chars().take(80).collect::<String>()) }
        } else if first.is_empty() {
            format!("Post by {name}")
        } else {
            first.chars().take(90).collect()
        };
        let mut doc = Doc::new(title, DocKind::Url, chapters);
        doc.author = name;
        doc.source = url.clone();
        Ok(import_of(doc, "x", &url, 0))
    })
}

// ---------------------------------------------------------------- Hacker News

const HN: &str = "https://hacker-news.firebaseio.com/v0/item/{}.json";

fn hn_comment<'a>(h: &'a dyn Http, cid: String, depth: u32, budget: Arc<Mutex<i32>>) -> BoxFuture<'a, Option<Chapter>> {
    Box::pin(async move {
        {
            let mut b = budget.lock().ok()?;
            if *b <= 0 {
                return None;
            }
            *b -= 1;
        }
        let item = get_json_ok(h, &HN.replace("{}", &cid)).await.ok()?;
        if item.is_null() || item.get("deleted").and_then(|v| v.as_bool()).unwrap_or(false) || item.get("dead").and_then(|v| v.as_bool()).unwrap_or(false) {
            return None;
        }
        let by = item.get("by").and_then(|v| v.as_str()).unwrap_or("someone");
        let mut blocks: Vec<Block> = Vec::new();
        if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
            if !text.is_empty() {
                blocks.extend(html_blocks(text));
            }
        }
        if depth < 2 {
            if let Some(kids) = item.get("kids").and_then(|v| v.as_array()) {
                for kid in kids.iter().take(3) {
                    let kid = match kid {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        _ => continue,
                    };
                    if let Some(sub) = hn_comment(h, kid, depth + 1, budget.clone()).await {
                        if !sub.blocks.is_empty() {
                            blocks.push(Block::p(sub.title.clone()).skipped());
                            for b in sub.blocks.into_iter().filter(|b| b.kind != BlockKind::H) {
                                blocks.push(Block::q(b.text).skipped_if(b.skip));
                            }
                        }
                    }
                }
            }
        }
        if !blocks.iter().any(is_head) {
            return None;
        }
        Some(Chapter::new(format!("Comment by {by}"), blocks))
    })
}

pub fn fetch_hn<'a>(h: &'a dyn Http, url: &'a str) -> BoxFuture<'a, Result<Import, SourceError>> {
    let url = url.to_string();
    Box::pin(async move {
        let parsed = Url::parse(&url).map_err(|_| SourceError::Failed("That Hacker News link has no item id.".to_string()))?;
        static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|&)id=(\d+)").unwrap());
        let id = ID.captures(parsed.query().unwrap_or("")).map(|c| c[1].to_string()).ok_or_else(|| SourceError::Failed("That Hacker News link has no item id.".to_string()))?;
        let item = get_json_ok(h, &HN.replace("{}", &id)).await?;
        if item.is_null() {
            return Err(SourceError::Failed("That Hacker News item is gone.".to_string()));
        }
        let by = item.get("by").and_then(|v| v.as_str()).unwrap_or("someone");
        let title = clean(item.get("title").and_then(|v| v.as_str()).unwrap_or(&format!("Hacker News item by {by}")));
        let mut story = vec![Block::h(title.clone())];
        if let Some(link) = item.get("url").and_then(|v| v.as_str()) {
            story.push(Block::p(link).skipped());
        }
        story.push(Block::p(format!(
            "{} points by {by}, {} comments",
            item.get("score").and_then(|v| v.as_i64()).unwrap_or(0),
            item.get("descendants").and_then(|v| v.as_i64()).unwrap_or(0)
        )).skipped());
        if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
            story.extend(html_blocks(text));
        }
        let mut chapters = vec![Chapter::new(title.clone(), story)];
        let budget = Arc::new(Mutex::new(12));
        if let Some(kids) = item.get("kids").and_then(|v| v.as_array()) {
            for kid in kids.iter().take(15) {
                let kid = match kid {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => continue,
                };
                if let Some(ch) = hn_comment(h, kid, 1, budget.clone()).await {
                    chapters.push(ch);
                }
            }
        }
        let mut doc = Doc::new(title, DocKind::Url, chapters);
        doc.author = by.to_string();
        doc.source = url.clone();
        Ok(import_of(doc, "hn", &url, 0))
    })
}

// ---------------------------------------------------------------- dispatch

async fn fetch_source(h: &dyn Http, key: &str, url: &str, opts: &Value) -> Result<Import, SourceError> {
    match key {
        "wikipedia" => fetch_wikipedia(h, url).await,
        "substack" => fetch_substack(h, url).await,
        "gdocs" => fetch_gdocs(h, url).await,
        "wattpad" => fetch_wattpad(h, url, opts).await,
        "feed" => fetch_feed(h, url, opts).await,
        "x" => fetch_x(h, url).await,
        "hn" => fetch_hn(h, url).await,
        "web" => {
            let doc = import::from_url(url).await.map_err(|e| SourceError::Failed(e.0))?;
            Ok(Import { doc, extra: json!({ "sources": { "kind": "web", "url": url } }), more_docs: Vec::new() })
        }
        "ao3" => Err(SourceError::blocked("Archive of Our Own", "HTTP 429")),
        "reddit" => Err(SourceError::blocked("Reddit", "HTTP 403")),
        "royalroad" => Err(SourceError::blocked("Royal Road", "HTTP 403 (Cloudflare)")),
        "fanfiction" => Err(SourceError::blocked("FanFiction", "HTTP 403 (Cloudflare)")),
        _ => Err(SourceError::Failed("No such source.".to_string())),
    }
}

// ---------------------------------------------------------------- dates

fn parse_timestamp(text: &str) -> f64 {
    let text = text.trim();
    if text.is_empty() {
        return 0.0;
    }
    if let Some(ts) = iso_timestamp(text) {
        return ts;
    }
    rfc2822_timestamp(text).unwrap_or(0.0)
}

fn iso_timestamp(text: &str) -> Option<f64> {
    let (date, rest) = text.split_once('T')?;
    let mut dp = date.split('-');
    let y: i32 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    let mut time = rest;
    let mut offset = 0i64;
    if let Some(idx) = rest.rfind(['+', '-']) {
        if idx > 0 {
            time = &rest[..idx];
            let sign = if rest.as_bytes()[idx] == b'-' { -1 } else { 1 };
            let zone = &rest[idx + 1..];
            let mut zp = zone.split(':');
            let hh: i64 = zp.next()?.parse().ok()?;
            let mm: i64 = zp.next().unwrap_or("0").parse().unwrap_or(0);
            offset = sign * (hh * 3600 + mm * 60);
        }
    }
    let time = time.trim_end_matches('Z');
    let mut tp = time.split(':');
    let hh: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next().unwrap_or("0").parse().unwrap_or(0);
    let ss: f64 = tp.next().unwrap_or("0").parse().unwrap_or(0.0);
    Some((days_from_civil(y, m, d) * 86400 + hh * 3600 + mi * 60) as f64 + ss - offset as f64)
}

fn rfc2822_timestamp(text: &str) -> Option<f64> {
    let text = text.rsplit_once(", ").map(|(_, rest)| rest).unwrap_or(text);
    let mut parts = text.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()?.to_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i32 = parts.next()?.parse().ok()?;
    let mut tp = parts.next()?.split(':');
    let hh: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let ss: f64 = tp.next().unwrap_or("0").parse().unwrap_or(0.0);
    let mut offset = 0i64;
    if let Some(zone) = parts.next() {
        let z = zone.trim();
        if z.starts_with('+') || z.starts_with('-') {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let digits: String = z.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 4 {
                let hh: i64 = digits[..2].parse().unwrap_or(0);
                let mm: i64 = digits[2..4].parse().unwrap_or(0);
                offset = sign * (hh * 3600 + mm * 60);
            }
        }
    }
    Some((days_from_civil(year, month, day) * 86400 + hh * 3600 + mi * 60) as f64 + ss - offset as f64)
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as i64;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era as i64 * 146097 + doe - 719468
}

// ---------------------------------------------------------------- storage helpers

fn feed_rows(kit: &Kit) -> Vec<Value> {
    kit.with_db(|c| {
        let mut stmt = c.prepare("select url, title, mode, last_seen, added from sources_feeds order by added desc")?;
        let rows = stmt.query_map([], |r| {
            Ok(json!({
                "url": r.get::<_, String>(0)?,
                "title": r.get::<_, String>(1)?,
                "mode": r.get::<_, String>(2)?,
                "last_seen": r.get::<_, f64>(3)?,
                "added": r.get::<_, f64>(4)?,
            }))
        })?;
        rows.collect()
    })
    .unwrap_or_default()
}

fn feed_exists(kit: &Kit, url: &str) -> bool {
    kit.with_db(|c| {
        c.query_row("select url from sources_feeds where url = ?1", [url], |_| Ok(1i64)).optional()
    })
    .ok()
    .flatten()
    .is_some()
}

use rusqlite::OptionalExtension;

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

fn append_body(kit: &Kit, doc_id: &str, body: &mut segment::Body, d: &Doc) -> Result<(), String> {
    let add = kit.build_body(&to_segment_doc(d));
    let base_p = body.paras.len();
    let base_s = body.segments.len();
    for ch in &add.chapters {
        body.chapters.push(ChapterSpan { title: ch.title.clone(), para: ch.para + base_p, seg: ch.seg + base_s });
    }
    body.paras.extend(add.paras);
    for (k, mut s) in add.segments.into_iter().enumerate() {
        s.i = base_s + k;
        s.para += base_p;
        body.segments.push(s);
    }
    body.chars = body.segments.iter().map(|s| s.text.chars().count()).sum();
    body.minutes = round1(body.chars as f64 / 15.0 / 60.0);
    // `kit.update_doc_body` round-trips the library row through `DocMeta`, whose `voice`
    // field is a plain String while the row returns null for "no voice". Save with an
    // explicitly built meta instead so a document without a voice can still gain chapters.
    let meta = kit.store().doc_row(doc_id).map_err(|e| e.to_string())?.ok_or("No such document.")?;
    let text = |key: &str| meta.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let cover = text("cover").trim_start_matches("/covers/").to_string();
    let dm = DocMeta {
        title: text("title"),
        author: text("author"),
        kind: text("kind"),
        source: text("source"),
        cover,
        created: meta.get("created").and_then(|v| v.as_f64()),
        voice: text("voice"),
        extra: meta.get("extra").cloned().unwrap_or_else(|| json!({})),
    };
    kit.store().save_doc(doc_id, &dm, body).map_err(|e| e.to_string())
}

async fn refresh_feed(kit: &Kit, row: &Value, limit: usize) -> Result<Value, SourceError> {
    let url = row.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let h = http();
    let response = get_ok(&*h, &url).await?;
    let feed = parse_feed(&response.body).map_err(SourceError::Failed)?;
    let last_seen = row.get("last_seen").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let mut items: Vec<FeedItem> = feed.items.iter().filter(|it| it.ts > last_seen).cloned().collect();
    items.sort_by(|a, b| a.ts.partial_cmp(&b.ts).unwrap_or(std::cmp::Ordering::Equal));
    if items.len() > limit {
        items = items.split_off(items.len() - limit);
    }
    let mut docs = Vec::new();
    let mode = row.get("mode").and_then(|v| v.as_str()).unwrap_or("digest");
    if !items.is_empty() {
        if mode == "items" {
            for it in &items {
                let d = feed_item_doc(it, &feed.title, &url);
                let extra = json!({ "sources": { "kind": "feed", "url": url, "mode": "items", "item": it.link } });
                if let Ok(row) = kit.save_new_doc(&d, Some(extra)) {
                    docs.push(row["id"].clone());
                }
            }
        } else {
            let chapters: Vec<Chapter> = items.iter().map(|it| Chapter::new(it.title.clone(), feed_blocks(it))).collect();
            let mut d = Doc::new(feed.title.clone(), DocKind::Url, chapters);
            d.author = feed.title.clone();
            d.source = url.clone();
            let extra = json!({ "sources": { "kind": "feed", "url": url, "mode": "digest", "items": items.len() } });
            if let Ok(row) = kit.save_new_doc(&d, Some(extra)) {
                docs.push(row["id"].clone());
            }
        }
    }
    let newest = feed.items.iter().map(|it| it.ts).fold(last_seen, f64::max);
    let _ = kit.store().tx(|c| {
        c.execute("update sources_feeds set title = ?1, last_seen = ?2 where url = ?3", rusqlite::params![feed.title, newest, url])
            .map(|_| ())
            .map_err(Into::into)
    });
    Ok(json!({ "url": url, "imported": docs.len(), "docs": docs, "items": items.len() }))
}

async fn refresh_all(kit: &Kit, limit: usize) -> usize {
    let mut total = 0;
    for row in feed_rows(kit) {
        if let Ok(result) = refresh_feed(kit, &row, limit).await {
            total += result.get("imported").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        }
    }
    total
}

// ---------------------------------------------------------------- background refresh

static REFRESH_STARTED: AtomicBool = AtomicBool::new(false);

/// Started lazily on the first Sources call: the app has no plugin setup hook. The first
/// pass is two minutes in (the Python feature's delay), then every six hours.
fn ensure_refresh_task(kit: &Kit) {
    if REFRESH_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let kit = kit.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(FIRST_REFRESH_DELAY)).await;
        loop {
            let _ = refresh_all(&kit, 5).await;
            tokio::time::sleep(Duration::from_secs(REFRESH_SECONDS)).await;
        }
    });
}

// ---------------------------------------------------------------- routes

fn supported(kit: &Kit) -> Reply {
    let mut sources = Vec::new();
    for (id, name, example, note) in ADAPTERS {
        let st = status_for(kit, id, "");
        sources.push(json!({
            "id": id, "name": name, "example": example, "note": note,
            "blocked": st["blocked"], "detail": st["detail"], "message": st["message"],
        }));
    }
    let blocked: Vec<String> = sources.iter().filter(|s| s["blocked"].as_bool().unwrap_or(false)).filter_map(|s| s["id"].as_str().map(str::to_string)).collect();
    Reply::ok(json!({ "sources": sources, "blocked": blocked, "max_chapters": MAX_CHAPTERS }))
}

fn retry(kit: &Kit, body: &Value) -> Reply {
    let key = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
    if adapter(key).is_none() || key == "web" {
        return Reply::err(404, "No such source.");
    }
    let mut data = runtime_blocks(kit);
    data.remove(key);
    let _ = kit.kv_set("sources", "blocked", &Value::Object(data));
    let st = status_for(kit, key, "");
    let mut out = st;
    out["id"] = json!(key);
    Reply::ok(out)
}

fn detect_route(kit: &Kit, req: &Request<'_>) -> Reply {
    let url = match normalize_url(&req.q("url")) {
        Ok(url) => url,
        Err(reply) => return reply,
    };
    let src = detect(&url);
    let id = src.get("id").and_then(|v| v.as_str()).unwrap_or("web");
    let st = status_for(kit, id, &url);
    Reply::ok(json!({
        "url": url, "source": src, "blocked": st["blocked"], "message": st["message"],
        "followable": id == "feed", "max_chapters": MAX_CHAPTERS,
    }))
}

fn clamp_chapters(value: Option<&Value>) -> usize {
    let n = match value {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    };
    (n.max(0) as usize).min(MAX_CHAPTERS)
}

fn import_source(kit: &Kit, body: &Value) -> Reply {
    let url = match normalize_url(body.get("url").and_then(|v| v.as_str()).unwrap_or("")) {
        Ok(url) => url,
        Err(reply) => return reply,
    };
    let src = detect(&url);
    let id = src.get("id").and_then(|v| v.as_str()).unwrap_or("web").to_string();
    let name = src.get("name").and_then(|v| v.as_str()).unwrap_or("that site").to_string();
    let st = status_for(kit, &id, &url);
    if st["blocked"].as_bool().unwrap_or(false) {
        return Reply::err(422, st["message"].as_str().unwrap_or("That site blocks this server."));
    }
    let opts = json!({ "chapters": clamp_chapters(body.get("chapters")), "mode": body.get("mode").and_then(|v| v.as_str()).unwrap_or("digest") });
    let kit2 = kit.clone();
    let url2 = url.clone();
    let id2 = id.clone();
    let job = kit.start_job("sources", None, move |progress: Progress| async move {
        progress.set(&format!("Reading {name}"), 0.1);
        let h = http();
        match fetch_source(&*h, &id2, &url2, &opts).await {
            Ok(imp) => {
                progress.set("Splitting chapters", 0.55);
                let row = kit2.save_new_doc(&imp.doc, Some(imp.extra.clone())).map_err(|e| e)?;
                for extra_doc in imp.more_docs {
                    let _ = kit2.save_new_doc(&extra_doc, Some(imp.extra.clone()));
                }
                progress.set("Ready", 0.99);
                Ok(row.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string())
            }
            Err(e) => {
                if let SourceError::Blocked { detail, .. } = &e {
                    record_blocked(&kit2, &id2, detail);
                }
                Err(e.message())
            }
        }
    });
    Reply::ok(json!({ "job": job, "source": src, "url": url }))
}

fn import_more(kit: &Kit, body: &Value) -> Reply {
    let doc_id = body.get("doc").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let Some((meta, body_doc)) = kit.doc(&doc_id) else {
        return Reply::err(404, "That document is not in the library.");
    };
    let src = meta.get("extra").and_then(|e| e.get("sources")).cloned().unwrap_or_else(|| json!({}));
    if src.get("kind").and_then(|v| v.as_str()) != Some("webnovel") {
        return Reply::err(400, "That document has no more chapters to import.");
    }
    let toc: Vec<Value> = src.get("toc").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let start = src.get("next").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
    if start >= toc.len() {
        return Reply::err(422, "Every chapter is already imported.");
    }
    let kind = src.get("adapter").and_then(|v| v.as_str()).unwrap_or("royalroad").to_string();
    let url = src.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let kit2 = kit.clone();
    let doc2 = doc_id.clone();
    let meta_title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let total = toc.len();
    let job = kit.start_job("sources", Some(&doc_id), move |progress: Progress| async move {
        progress.set("Reading the next chapters", 0.15);
        let h = http();
        let (chapters, taken) = fetch_more(&*h, &url, &toc, start, MAX_CHAPTERS, &kind).await.map_err(|e| e.message())?;
        if chapters.is_empty() {
            return Err("Those chapters had no readable text.".to_string());
        }
        let mut body = body_doc;
        let d = Doc::new(meta_title, DocKind::Url, chapters);
        append_body(&kit2, &doc2, &mut body, &d)?;
        let mut merged = src.as_object().cloned().unwrap_or_default();
        merged.insert("next".into(), json!(start + taken));
        let mut values = Map::new();
        values.insert("sources".into(), Value::Object(merged));
        let _ = kit2.set_doc_extra(&doc2, values);
        progress.set("Ready", 0.99);
        Ok(doc2)
    });
    Reply::ok(json!({ "job": job, "doc": doc_id, "next": start, "total": total }))
}

fn list_feeds(kit: &Kit) -> Reply {
    Reply::ok(json!({ "feeds": feed_rows(kit) }))
}

async fn follow_feed(kit: &Kit, body: &Value) -> Reply {
    let url = match normalize_url(body.get("url").and_then(|v| v.as_str()).unwrap_or("")) {
        Ok(url) => url,
        Err(reply) => return reply,
    };
    let mode = if body.get("mode").and_then(|v| v.as_str()) == Some("items") { "items" } else { "digest" };
    if feed_exists(kit, &url) {
        return Reply::err(409, "You already follow that feed.");
    }
    let st = status_for(kit, "feed", "");
    if st["blocked"].as_bool().unwrap_or(false) {
        return Reply::err(422, st["message"].as_str().unwrap_or("That feed is blocked from this server."));
    }
    let h = http();
    let feed = match get_ok(&*h, &url).await {
        Ok(response) => match parse_feed(&response.body) {
            Ok(feed) => feed,
            Err(e) => return Reply::err(422, e),
        },
        Err(e) => return Reply::err(422, e.message()),
    };
    let now = crate::store::now();
    if let Err(e) = kit.store().tx(|c| {
        c.execute(
            "insert into sources_feeds (url, title, mode, last_seen, added) values (?1,?2,?3,?4,?5)",
            rusqlite::params![url, feed.title, mode, 0.0f64, now],
        )
        .map(|_| ())
        .map_err(Into::into)
    }) {
        return Reply::err(500, format!("Could not follow that feed ({e})."));
    }
    let row = feed_rows(kit).into_iter().find(|r| r["url"].as_str() == Some(&url)).unwrap_or_else(|| json!({}));
    Reply::ok(row)
}

fn unfollow_feed(kit: &Kit, req: &Request<'_>) -> Reply {
    let url = req.q("url").trim().to_string();
    if url.is_empty() || !feed_exists(kit, &url) {
        return Reply::err(404, "You do not follow that feed.");
    }
    let _ = kit.store().tx(|c| c.execute("delete from sources_feeds where url = ?1", [&url]).map(|_| ()).map_err(Into::into));
    Reply::ok(json!({ "ok": true, "url": url }))
}

fn refresh_feeds(kit: &Kit, body: &Value) -> Reply {
    let only = body.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let rows: Vec<Value> = feed_rows(kit).into_iter().filter(|r| only.is_empty() || r["url"].as_str() == Some(&only)).collect();
    if !only.is_empty() && rows.is_empty() {
        return Reply::err(404, "You do not follow that feed.");
    }
    if rows.is_empty() {
        return Reply::ok(json!({ "job": "", "feeds": 0, "imported": 0 }));
    }
    let count = rows.len();
    let kit2 = kit.clone();
    let job = kit.start_job("sources", None, move |progress: Progress| async move {
        let mut total = 0usize;
        for (i, row) in rows.iter().enumerate() {
            let label = row.get("title").and_then(|v| v.as_str()).filter(|t| !t.is_empty()).or_else(|| row.get("url").and_then(|v| v.as_str())).unwrap_or("feed");
            progress.set(&format!("Checking {label}"), 0.1 + 0.8 * i as f64 / count.max(1) as f64);
            match refresh_feed(&kit2, row, DEFAULT_FEED_ITEMS).await {
                Ok(result) => total += result.get("imported").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                Err(SourceError::Blocked { detail, .. }) => {
                    record_blocked(&kit2, "feed", &detail);
                    return Err(SourceError::blocked("That feed", detail).message());
                }
                Err(SourceError::Failed(_)) => {}
            }
        }
        progress.set("Ready", 0.99);
        Ok(format!("{total} document{} imported", if total == 1 { "" } else { "s" }))
    });
    Reply::ok(json!({ "job": job, "feeds": count }))
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        ensure_refresh_task(kit);
        match (req.method, req.parts.as_slice()) {
            ("GET", ["supported"]) => supported(kit),
            ("POST", ["retry"]) => retry(kit, req.body),
            ("GET", ["detect"]) => detect_route(kit, &req),
            ("POST", ["import"]) => import_source(kit, req.body),
            ("POST", ["more"]) => import_more(kit, req.body),
            ("GET", ["feeds"]) => list_feeds(kit),
            ("POST", ["feeds"]) => follow_feed(kit, req.body).await,
            ("DELETE", ["feeds"]) => unfollow_feed(kit, &req),
            ("POST", ["feeds", "refresh"]) => refresh_feeds(kit, req.body),
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- helpers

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

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::AppState;
    use crate::plugins::{self, kit::{Kit, Request}};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;

    static TEST_HTTP_LOCK: Mutex<()> = Mutex::new(());

    struct Fake {
        routes: Vec<(&'static str, u16, &'static [u8])>,
    }

    impl Http for Fake {
        fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<HttpResponse, String>> {
            let found = self.routes.iter().find(|(needle, _, _)| url.contains(needle)).map(|(_, status, body)| (*status, body.to_vec()));
            let url = url.to_string();
            Box::pin(async move {
                match found {
                    Some((status, body)) => Ok(HttpResponse { status, body, url }),
                    None => Ok(HttpResponse { status: 404, body: Vec::new(), url }),
                }
            })
        }
    }

    fn install(fake: Arc<dyn Http>) -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_HTTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *TEST_HTTP.lock().unwrap_or_else(|e| e.into_inner()) = Some(fake);
        guard
    }

    fn uninstall() {
        *TEST_HTTP.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn kit() -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        let kit = Kit::new(state);
        kit.execute_schema(SCHEMA).unwrap();
        (dir, kit)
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

    async fn wait_job(kit: &Kit, id: &str) -> crate::store::JobRow {
        for _ in 0..400 {
            if let Some(job) = kit.store().job(id).unwrap() {
                if job.status == "done" || job.status == "error" {
                    return job;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job {id} never finished");
    }

    const ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title>Test Feed</title>
  <entry><title>Older</title><link rel="alternate" href="https://example.com/1"/>
    <published>2025-12-01T10:00:00+00:00</published><content type="html">&lt;p&gt;Old body&lt;/p&gt;</content></entry>
  <entry><title>Newer</title><link href="https://example.com/2"/>
    <published>2025-12-02T10:00:00+00:00</published><content type="html">&lt;p&gt;New body&lt;/p&gt;</content></entry>
</feed>"#;

    const RSS: &str = r#"<?xml version="1.0"?><rss version="2.0"><channel><title>RSS Feed</title>
  <item><title>One</title><link>https://example.com/a</link>
    <pubDate>Mon, 01 Dec 2025 10:00:00 GMT</pubDate><description>Body one</description></item>
  <item><title>Two</title><link>https://example.com/b</link>
    <pubDate>Tue, 02 Dec 2025 10:00:00 GMT</pubDate>
    <description><![CDATA[<p>Body <b>two</b></p>]]></description></item>
</channel></rss>"#;

    const WIKI_HTML: &str = r#"<html><body>
  <section><table class="infobox"><tr><td>Infobox noise</td></tr></table>
    <p>The <b>Lorelei</b> is a rock on the Rhine.</p></section>
  <section><h2>Etymology</h2><p>The name comes from <i>lureln</i>.</p>
    <ul><li>First claim</li><li>Second claim</li></ul></section>
  <section><h2>References</h2><p>Reference text that must not be read.</p></section>
  <section><h2>External links</h2><p>Link farm.</p></section>
</body></html>"#;

    // ------------------------------------------------------------ detection

    #[test]
    fn detection_by_url() {
        let cases = [
            ("https://en.wikipedia.org/wiki/Lorelei", "wikipedia"),
            ("https://de.wikipedia.org/wiki/Loreley", "wikipedia"),
            ("https://slowseeing.substack.com/p/what-is-an-essay", "substack"),
            ("https://www.slowseeing.in/p/what-is-an-essay", "substack"),
            ("https://docs.google.com/document/d/abc123/edit", "gdocs"),
            ("https://docs.google.com/document/d/e/2PACX-1vabc/pub", "gdocs"),
            ("https://archiveofourown.org/works/12345/chapters/1", "ao3"),
            ("https://www.royalroad.com/fiction/21220/mother-of-learning", "royalroad"),
            ("https://www.fanfiction.net/s/1/1/", "fanfiction"),
            ("https://www.wattpad.com/story/8351907-mr-romance", "wattpad"),
            ("https://x.com/jack/status/20", "x"),
            ("https://twitter.com/jack/status/20?s=20", "x"),
            ("https://news.ycombinator.com/item?id=1", "hn"),
            ("https://old.reddit.com/r/programming/comments/1/x/", "reddit"),
            ("https://simonwillison.net/atom/everything/", "feed"),
            ("https://example.com/feed.xml", "feed"),
            ("https://example.com/blog/rss/", "feed"),
            ("https://example.com/an-article", "web"),
            ("example.com/an-article", "web"),
        ];
        for (url, kind) in cases {
            let normalized = normalize_url(url).ok().unwrap();
            assert_eq!(detect(&normalized)["id"], kind, "{url}");
        }
    }

    #[test]
    fn unsupported_links_are_refused_before_any_fetch() {
        assert!(normalize_url("not a link at all").is_err());
    }

    // ------------------------------------------------------------ chapters and cleaning

    #[test]
    fn chapter_split_breaks_at_headings_with_body_and_keeps_a_titled_first_chapter() {
        let blocks = vec![
            Block::p("Opening words."),
            Block::h("Second part"),
            Block::p("More words."),
            Block::h("Third part"),
            Block::p("Last words."),
            Block::h("Empty tail"),
        ];
        let chapters = split_chapters(&blocks, "The Whole");
        assert_eq!(chapters.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), vec!["The Whole", "Second part", "Third part"]);
        assert_eq!(chapters[0].blocks[0].text, "Opening words.");
        assert!(chapters.iter().all(|c| c.blocks.iter().any(is_head)));
    }

    #[test]
    fn html_cleaning_drops_scripts_navigation_figures_and_note_markers() {
        let raw = r#"<html><body>
      <nav>menu</nav><script>alert(1)</script>
      <h2>First part</h2>
      <p>The Lorelei ( / ˈ l ɒr ə l aɪ / LORR -ə-ly ; German : Loreley , pronounced [ ˈloːʁəlaɪ ] ) is a rock.<sup>[1]</sup></p>
      <figure><img src="x.jpg"><figcaption>a picture</figcaption></figure>
      <blockquote>Quoted words.</blockquote>
      <ul><li>One item</li><li>Two item</li></ul>
      <p>Last line.</p>
    </body></html>"#;
        let blocks = blocks_from_html(raw, DropExtra::default());
        let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
        assert!(!texts.contains(&"menu") && !texts.iter().any(|t| t.contains("alert")));
        assert!(!texts.contains(&"a picture") && !texts.iter().any(|t| t.contains("[1]")));
        assert!(!texts.iter().any(|t| t.contains('ˈ') || t.contains("pronounced")), "{texts:?}");
        assert_eq!(blocks.iter().map(|b| b.kind.as_str()).collect::<Vec<_>>(), vec!["h", "p", "q", "p", "p", "p"]);
        assert_eq!(blocks[3].text, "One item");
        assert_eq!(blocks[5].text, "Last line.");
    }

    #[test]
    fn plain_text_fragments_still_become_paragraphs() {
        let blocks = html_blocks("A first thought.\n\nA second thought.");
        assert_eq!(blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>(), vec!["A first thought.", "A second thought."]);
    }

    // ------------------------------------------------------------ wikipedia

    #[tokio::test]
    async fn wikipedia_uses_sections_as_chapters_and_drops_references_and_infobox() {
        let fake = Arc::new(Fake { routes: vec![("en.wikipedia.org/api/rest_v1/page/html/Lorelei", 200, WIKI_HTML.as_bytes())] });
        let _g = install(fake);
        let imp = fetch_wikipedia(&*http(), "https://en.wikipedia.org/wiki/Lorelei").await.unwrap();
        uninstall();
        let doc = imp.doc;
        assert_eq!(doc.title, "Lorelei");
        assert_eq!(doc.author, "Wikipedia");
        assert_eq!(doc.chapters.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), vec!["Lorelei", "Etymology"]);
        let joined = doc.chapters.iter().flat_map(|c| c.blocks.iter()).map(|b| b.text.as_str()).collect::<Vec<_>>().join(" ");
        assert!(!joined.contains("Infobox noise") && !joined.contains("Reference text") && !joined.contains("Link farm"));
        assert!(joined.contains("First claim"));
    }

    // ------------------------------------------------------------ feeds

    #[test]
    fn atom_and_rss_feeds_parse_with_newest_first() {
        let atom = parse_feed(ATOM.as_bytes()).unwrap();
        assert_eq!(atom.title, "Test Feed");
        assert_eq!(atom.items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), vec!["Newer", "Older"]);
        assert_eq!(atom.items[0].link, "https://example.com/2");
        assert!(atom.items[0].ts > atom.items[1].ts && atom.items[1].ts > 0.0);

        let rss = parse_feed(RSS.as_bytes()).unwrap();
        assert_eq!(rss.title, "RSS Feed");
        assert_eq!(rss.items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), vec!["Two", "One"]);
        assert!(rss.items[0].html.contains("<b>two</b>"));
    }

    #[tokio::test]
    async fn feed_import_limits_items_and_keeps_each_item_a_chapter() {
        let fake = Arc::new(Fake { routes: vec![("example.com/atom", 200, ATOM.as_bytes())] });
        let _g = install(fake);
        let imp = fetch_feed(&*http(), "https://example.com/atom", &json!({"chapters":1})).await.unwrap();
        uninstall();
        assert_eq!(imp.doc.title, "Test Feed");
        assert_eq!(imp.doc.chapters.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), vec!["Newer"]);
        assert_eq!(imp.extra["sources"]["items"], 1);
    }

    #[tokio::test]
    async fn feed_items_mode_makes_one_document_per_item() {
        let fake = Arc::new(Fake { routes: vec![("example.com/atom", 200, ATOM.as_bytes())] });
        let _g = install(fake);
        let imp = fetch_feed(&*http(), "https://example.com/atom", &json!({"chapters":2,"mode":"items"})).await.unwrap();
        uninstall();
        assert_eq!(imp.doc.title, "Newer");
        assert_eq!(imp.more_docs.iter().map(|d| d.title.as_str()).collect::<Vec<_>>(), vec!["Older"]);
    }

    #[tokio::test]
    async fn a_feed_with_no_items_says_so() {
        let fake = Arc::new(Fake { routes: vec![("example.com/feed.xml", 200, b"<rss version='2.0'><channel><title>Empty</title></channel></rss>")] });
        let _g = install(fake);
        let err = match fetch_feed(&*http(), "https://example.com/feed.xml", &json!({})).await {
            Ok(_) => panic!("an empty feed must fail"),
            Err(e) => e,
        };
        uninstall();
        assert!(err.message().contains("no items"), "{err:?}");
    }

    // ------------------------------------------------------------ X

    #[tokio::test]
    async fn x_thread_keeps_only_the_author_and_orders_by_time() {
        let status = json!({"id":"2","text":"Second post","created_timestamp":200,"author":{"screen_name":"ann","name":"Ann"}});
        let thread = json!([
            {"id":"2","text":"Second post","created_timestamp":200,"author":{"screen_name":"ann"}},
            {"id":"1","text":"First post","created_timestamp":100,"author":{"screen_name":"ann"}},
            {"id":"3","text":"A reply by someone else","created_timestamp":300,"author":{"screen_name":"bob"}},
        ]);
        let body = json!({"status":status,"thread":thread}).to_string();
        let leaked: &'static [u8] = Box::leak(body.into_bytes().into_boxed_slice());
        let fake = Arc::new(Fake { routes: vec![("api.fxtwitter.com/2/status/2", 200, leaked)] });
        let _g = install(fake);
        let imp = fetch_x(&*http(), "https://x.com/ann/status/2").await.unwrap();
        uninstall();
        assert_eq!(imp.doc.chapters.len(), 2);
        assert_eq!(imp.doc.chapters.iter().map(|c| c.blocks[0].text.as_str()).collect::<Vec<_>>(), vec!["First post", "Second post"]);
        assert_eq!(imp.doc.author, "Ann");
    }

    #[tokio::test]
    async fn x_post_walks_up_its_own_reply_chain_when_there_is_no_thread() {
        let first = json!({"status":{"id":"1","text":"First post","created_timestamp":100,"author":{"screen_name":"ann","name":"Ann"}}});
        let second = json!({"status":{"id":"2","text":"Second post","created_timestamp":200,"replying_to_status":"1","author":{"screen_name":"ann","name":"Ann"}}});
        let first: &'static [u8] = Box::leak(first.to_string().into_bytes().into_boxed_slice());
        let second: &'static [u8] = Box::leak(second.to_string().into_bytes().into_boxed_slice());
        let fake = Arc::new(Fake { routes: vec![("api.fxtwitter.com/2/status/1", 200, first), ("api.fxtwitter.com/2/status/2", 200, second)] });
        let _g = install(fake);
        let imp = fetch_x(&*http(), "https://x.com/ann/status/2").await.unwrap();
        uninstall();
        assert_eq!(imp.doc.chapters.iter().map(|c| c.blocks[0].text.as_str()).collect::<Vec<_>>(), vec!["First post", "Second post"]);
    }

    // ------------------------------------------------------------ routes

    #[tokio::test]
    async fn supported_marks_the_sites_that_refuse_this_server() {
        let (_dir, kit) = kit();
        let (status, d) = call(&kit, "GET", "sources/supported", json!(null)).await;
        assert_eq!(status, 200);
        let by_id: HashMap<&str, &Value> = d["sources"].as_array().unwrap().iter().map(|s| (s["id"].as_str().unwrap(), s)).collect();
        assert_eq!(by_id["wikipedia"]["blocked"], false);
        for key in ["reddit", "ao3", "royalroad", "fanfiction"] {
            assert_eq!(by_id[key]["blocked"], true, "{key}");
            assert!(by_id[key]["message"].as_str().unwrap().contains("blocks this server"));
        }
        assert_eq!(by_id["substack"]["blocked"], false);
        let blocked: Vec<&str> = d["blocked"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(blocked.iter().all(|k| ["reddit", "ao3", "royalroad", "fanfiction"].contains(k)));
    }

    #[tokio::test]
    async fn detect_reports_substack_dot_com_as_blocked_but_its_custom_domain_as_usable() {
        let (_dir, kit) = kit();
        let (_, blocked) = call_q(&kit, "sources/detect", &[("url", "https://x.substack.com/p/a-post")]).await;
        assert_eq!(blocked["source"]["id"], "substack");
        assert_eq!(blocked["blocked"], true);
        let (_, usable) = call_q(&kit, "sources/detect", &[("url", "https://www.example.com/p/a-post")]).await;
        assert_eq!(usable["source"]["id"], "substack");
        assert_eq!(usable["blocked"], false);
    }

    #[tokio::test]
    async fn import_of_a_blocked_site_is_refused_with_a_clear_message() {
        let (_dir, kit) = kit();
        let (status, d) = call(&kit, "POST", "sources/import", json!({"url":"https://old.reddit.com/r/x/comments/1/"})).await;
        assert_eq!(status, 422);
        let detail = d["detail"].as_str().unwrap();
        assert!(detail.contains("blocks this server") && detail.contains("Reddit"), "{detail}");
    }

    #[tokio::test]
    async fn import_route_stores_the_document_and_the_job_finishes() {
        let (_dir, kit) = kit();
        let fake = Arc::new(Fake { routes: vec![("en.wikipedia.org/api/rest_v1/page/html/Thing", 200, WIKI_HTML.as_bytes())] });
        let _g = install(fake);
        let (status, r) = call(&kit, "POST", "sources/import", json!({"url":"https://en.wikipedia.org/wiki/Thing"})).await;
        assert_eq!(status, 200, "{r}");
        let job = wait_job(&kit, r["job"].as_str().unwrap()).await;
        uninstall();
        assert_eq!(job.status, "done", "{job:?}");
        let doc_id = job.result;
        let doc = kit.doc(&doc_id).unwrap().0;
        assert_eq!(doc["title"], "Thing");
        assert_eq!(doc["extra"]["sources"]["kind"], "wikipedia");
    }

    #[tokio::test]
    async fn import_more_appends_chapters_and_advances_the_cursor() {
        let (_dir, kit) = kit();
        let first = Doc::new("Novel", DocKind::Url, vec![Chapter::new("One", vec![Block::p("Chapter one.")])]);
        let extra = json!({"sources":{"kind":"webnovel","adapter":"wattpad","url":"https://example.com/f/1",
            "toc":[{"title":"One","url":"u1","id":"p1"},{"title":"Two","url":"u2","id":"p2"}],"next":1,"total":2}});
        let row = kit.save_new_doc(&first, Some(extra)).unwrap();
        let fake = Arc::new(Fake { routes: vec![("wattpad.com/apiv2/storytext?id=p2", 200, b"<p>Chapter two.</p>")] });
        let _g = install(fake);
        let (status, r) = call(&kit, "POST", "sources/more", json!({"doc":row["id"]})).await;
        assert_eq!(status, 200, "{r}");
        let job = wait_job(&kit, r["job"].as_str().unwrap()).await;
        uninstall();
        assert_eq!(job.status, "done", "{job:?}");
        let (doc, body) = kit.doc(row["id"].as_str().unwrap()).unwrap();
        assert_eq!(body.chapters.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), vec!["One", "Two"]);
        assert_eq!(doc["extra"]["sources"]["next"], 2);
        for seg in &body.segments {
            let para = &body.paras[seg.para];
            assert_eq!(crate::segment::char_slice(&para.text, seg.o, seg.o + seg.n), seg.text);
        }
    }

    #[tokio::test]
    async fn follow_refresh_and_unfollow_a_feed() {
        let (_dir, kit) = kit();
        let fake = Arc::new(Fake { routes: vec![("example.com/atom", 200, ATOM.as_bytes())] });
        let _g = install(fake);
        let (status, followed) = call(&kit, "POST", "sources/feeds", json!({"url":"https://example.com/atom"})).await;
        assert_eq!(status, 200, "{followed}");
        assert_eq!(followed["title"], "Test Feed");
        assert_eq!(call(&kit, "POST", "sources/feeds", json!({"url":"https://example.com/atom"})).await.0, 409);

        let (_, feeds) = call(&kit, "GET", "sources/feeds", json!(null)).await;
        assert_eq!(feeds["feeds"].as_array().unwrap().len(), 1);
        assert_eq!(feeds["feeds"][0]["mode"], "digest");

        let (_, r) = call(&kit, "POST", "sources/feeds/refresh", json!({})).await;
        let job = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(job.status, "done");
        assert_eq!(job.result, "1 document imported");
        let (_, feeds) = call(&kit, "GET", "sources/feeds", json!(null)).await;
        assert!(feeds["feeds"][0]["last_seen"].as_f64().unwrap() > 0.0);

        let (_, r) = call(&kit, "POST", "sources/feeds/refresh", json!({})).await;
        let again = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(again.result, "0 documents imported");
        uninstall();

        let docs = kit.store().list_docs().unwrap();
        assert_eq!(docs.iter().map(|d| d["title"].as_str().unwrap()).collect::<Vec<_>>(), vec!["Test Feed"]);

        let (status, _) = call_q(&kit, "sources/feeds", &[("url", "https://example.com/atom")]).await;
        let _ = status;
        let parts: Vec<&str> = "sources/feeds".split('/').collect();
        let q: HashMap<String, String> = [("url".to_string(), "https://example.com/atom".to_string())].into();
        let body = json!(null);
        let req = Request { method: "DELETE", parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(&kit, parts[0], req).await.unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(call(&kit, "GET", "sources/feeds", json!(null)).await.1["feeds"], json!([]));
        let req = Request { method: "DELETE", parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        assert_eq!(plugins::route(&kit, parts[0], req).await.unwrap().status, 404);
    }

    #[tokio::test]
    async fn following_a_blocked_site_is_refused() {
        let (_dir, kit) = kit();
        let (status, _) = call(&kit, "POST", "sources/feeds", json!({"url":"https://old.reddit.com/r/x/.rss"})).await;
        assert_eq!(status, 422);
    }

    #[test]
    fn registration_is_visible_to_the_app() {
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "sources").unwrap();
        assert_eq!(me["ok"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "sources" && w["css"] == true));
    }

    // ------------------------------------------------------------ live (opt-in)

    #[tokio::test]
    #[ignore]
    async fn live_wikipedia_reads_a_real_article() {
        let imp = fetch_wikipedia(&*http(), "https://en.wikipedia.org/wiki/Lorelei").await.unwrap();
        let titles: Vec<&str> = imp.doc.chapters.iter().map(|c| c.title.as_str()).collect();
        println!("live wikipedia: {} chapters {titles:?}", titles.len());
        assert!(titles.len() >= 2, "{titles:?}");
    }

    #[tokio::test]
    #[ignore]
    async fn live_atom_feed_parses() {
        let imp = fetch_feed(&*http(), "https://simonwillison.net/atom/everything/", &json!({"chapters":5})).await.unwrap();
        println!("live feed: {:?} ({} items)", imp.doc.title, imp.doc.chapters.len());
        assert!(!imp.doc.chapters.is_empty());
    }
}
