//! Links and articles: the port of `from_url`, `_from_x`, `_tidy_web` and `_fetch`.
//!
//! `httpx` becomes `reqwest` (rustls). `trafilatura` is replaced by a
//! readability-style main-content pick (the densest paragraph container) and the
//! `_br_paragraphs` fallback for old layout pages, then the same tidy pass.

use std::sync::LazyLock;

use regex::Regex;
use scraper::{ElementRef, Html};
use url::Url;

use super::epub::from_epub;
use super::html::{blocks_to_chapters, br_paragraph_blocks, from_html, html_blocks, DropRules};
use super::model::{Block, BlockKind, Chapter, Doc, DocKind, ImportError, ImportResult};

fn text_chars(blocks: &[Block]) -> usize {
    blocks.iter().map(|b| b.text.chars().count()).sum()
}
use super::pdf::from_pdf;
use super::text::{clean, from_markdown, from_text};

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0 Safari/537.36";
pub const BOT_UA: &str = "Lorelei/1.0 (self-hosted read-aloud app; https://github.com/amadean/lorelei)";

/// Sites that ask for a descriptive agent and rate-limit browser-looking scrapers.
const POLITE_HOSTS: &[&str] = &["wikipedia.org", "wikimedia.org", "wiktionary.org", "wikisource.org", "gutenberg.org", "arxiv.org"];

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("http client")
});

pub(crate) fn user_agent(url: &str) -> &'static str {
    let host = Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.to_lowercase())).unwrap_or_default();
    if POLITE_HOSTS.iter().any(|p| host.ends_with(p)) {
        BOT_UA
    } else {
        UA
    }
}

pub(crate) async fn fetch(url: &str) -> ImportResult<reqwest::Response> {
    let response = CLIENT
        .get(url)
        .header(reqwest::header::USER_AGENT, user_agent(url))
        .header(reqwest::header::ACCEPT_LANGUAGE, "en")
        .send()
        .await
        .map_err(|e| ImportError::new(format!("That link could not be reached ({}).", e.without_url())))?;
    if response.status().as_u16() >= 400 {
        return Err(ImportError::new(format!("That link answered HTTP {}.", response.status().as_u16())));
    }
    Ok(response)
}

fn header(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase()
}

// ---------------------------------------------------------------- X / Twitter

static X_STATUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/([^/]+)/status/(\d+)").unwrap());

/// One post through the keyless fxtwitter API, the same one the Python app uses.
pub async fn from_x(url: &str) -> ImportResult<Doc> {
    let parsed = Url::parse(url).map_err(|_| ImportError::new("That link has no post id."))?;
    let caps = X_STATUS.captures(parsed.path()).ok_or_else(|| ImportError::new("That X link has no post id."))?;
    let user = caps[1].to_string();
    let sid = caps[2].to_string();
    let response = fetch(&format!("https://api.fxtwitter.com/{user}/status/{sid}")).await?;
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|_| ImportError::new("That post has no text to read."))?;
    let tweet = body.get("tweet").cloned().unwrap_or(serde_json::Value::Null);
    let author = tweet
        .get("author")
        .and_then(|a| a.get("name"))
        .and_then(|n| n.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| user.clone());

    let mut paras: Vec<String> = Vec::new();
    let article = tweet.get("article");
    if let Some(content) = article.and_then(|a| a.get("content")) {
        if let Some(blocks) = content.get("blocks").and_then(|b| b.as_array()) {
            for blk in blocks {
                if let Some(text) = blk.get("text").and_then(|t| t.as_str()) {
                    paras.push(clean(text));
                }
            }
        }
    }
    let text = tweet.get("text").and_then(|t| t.as_str()).unwrap_or("");
    let mut from_text: Vec<String> = PARA_SPLIT.split(text).map(clean).filter(|p| !p.is_empty()).collect();
    from_text.extend(paras);
    let mut paras = from_text;
    if let Some(quote) = tweet.get("quote") {
        if let Some(qtext) = quote.get("text").and_then(|t| t.as_str()) {
            let qauthor = quote
                .get("author")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            paras.push(clean(&format!("Quoting {qauthor}: {qtext}")));
        }
    }
    if paras.is_empty() {
        return Err(ImportError::new("That post has no text to read."));
    }
    let title = article
        .and_then(|a| a.get("title"))
        .and_then(|t| t.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("Post by {author}"));
    Ok(Doc {
        title: title.clone(),
        author,
        kind: DocKind::Url,
        source: url.to_string(),
        chapters: vec![Chapter::new(title, paras.into_iter().map(Block::p).collect())],
        ..Doc::default()
    })
}

static PARA_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*\n").unwrap());

// ---------------------------------------------------------------- tidy pass

static TIDY_SUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<sup>.*?</sup>").unwrap());
static TIDY_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</?\w+[^>]*>").unwrap());
static TIDY_IPA_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*[ːəɪʊʁɐɛɔæʃʒθðŋ][^\]]*\]").unwrap());
static TIDY_IPA_SLASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/[^/\s()]*[ːəɪʊʁɐɛɔæʃʒθðŋˈˌ][^/()]*/").unwrap());
static TIDY_EMPTY_SLASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(\s*//\s*").unwrap());
static TIDY_RESPELLING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(\s*[A-Z]{2,}(-[a-zəɪ]+)+;\s*").unwrap());
static TIDY_PRONOUNCED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bpronounced\s+(or\s+)?[;,)]").unwrap());
static TIDY_EMPTY_PARENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(\s*[;,]?\s*\)").unwrap());
static TIDY_SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}").unwrap());

static JUNK_SECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(references|external links|see also|further reading|notes|footnotes|sources|bibliography|citations|more recent articles|related( (posts|articles|stories))?|recommended|comments?|share( this)?|read more|popular|trending|subscribe|newsletter|about the author|tags|categories|archives?)\s*:?$",
    )
    .unwrap()
});

/// Clean what article extractors leave behind and dim trailing site furniture.
pub fn tidy_web(doc: &mut Doc) {
    for ch in doc.chapters.iter_mut() {
        for b in ch.blocks.iter_mut() {
            let mut t = b.text.clone();
            t = TIDY_SUP.replace_all(&t, "").to_string();
            t = TIDY_TAG.replace_all(&t, "").to_string();
            t = t.replace("\\[", "[").replace("\\]", "]").replace("\\*", "*").replace("\\_", "_");
            t = TIDY_IPA_BRACKET.replace_all(&t, "").to_string();
            t = TIDY_IPA_SLASH.replace_all(&t, "").to_string();
            t = TIDY_EMPTY_SLASH.replace_all(&t, "(").to_string();
            t = TIDY_RESPELLING.replace_all(&t, "(").to_string();
            t = TIDY_PRONOUNCED.replace_all(&t, "").to_string();
            t = t.replace('ⓘ', "");
            t = TIDY_EMPTY_PARENS.replace_all(&t, "").to_string();
            t = TIDY_SPACES.replace_all(&t, " ").to_string().replace(" ,", ",").replace("( ", "(");
            b.text = t.trim().to_string();
        }
        ch.blocks.retain(|b| !b.text.is_empty());
    }
    // Everything from the first junk section heading onward is shown dimmed, not read.
    let mut junk = false;
    for ch in doc.chapters.iter_mut() {
        if JUNK_SECTION.is_match(ch.title.trim()) {
            junk = true;
        }
        for b in ch.blocks.iter_mut() {
            if b.kind == BlockKind::H && JUNK_SECTION.is_match(b.text.trim()) {
                junk = true;
            }
            if junk {
                b.skip = true;
            }
        }
    }
    if doc.author.chars().count() > 60 || AUTHOR_JUNK.is_match(&doc.author) {
        doc.author.clear();
    }
}

static AUTHOR_JUNK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)authority control|viaf|wikipedia").unwrap());

// ---------------------------------------------------------------- article body

/// Readability-style main content: the element carrying the most paragraph text.
fn main_content_html(html: &str) -> Option<String> {
    let soup = Html::parse_document(html);
    let mut best: Option<(usize, String)> = None;
    for node in soup.tree.root().descendants() {
        let Some(el) = ElementRef::wrap(node) else { continue };
        if !matches!(el.value().name(), "article" | "main" | "div" | "section" | "body") {
            continue;
        }
        let mut total = 0usize;
        for p in el.select(&scraper::Selector::parse("p").expect("selector")) {
            total += p.text().collect::<String>().chars().count();
        }
        if best.as_ref().map(|(len, _)| total > *len).unwrap_or(true) && total > 0 {
            best = Some((total, el.html()));
        }
    }
    best.filter(|(len, _)| *len >= 200).map(|(_, html)| html)
}

fn page_title(html: &str) -> String {
    let soup = Html::parse_document(html);
    let sel = scraper::Selector::parse("title").expect("selector");
    soup.select(&sel).next().map(|e| clean(&e.text().collect::<String>())).unwrap_or_default()
}

fn meta_author(html: &str) -> String {
    let soup = Html::parse_document(html);
    let sel = scraper::Selector::parse("meta[name=author], meta[property='og:site_name']").expect("selector");
    soup.select(&sel)
        .filter_map(|e| e.value().attr("content").map(|c| clean(c)))
        .find(|c| !c.is_empty())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- from_url

pub async fn from_url(url: &str) -> ImportResult<Doc> {
    let mut url = url.trim().to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        url = format!("https://{url}");
    }
    let parsed = Url::parse(&url).map_err(|_| ImportError::new("That link is not a valid address."))?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if host.ends_with("x.com") || host.ends_with("twitter.com") {
        return from_x(&url).await;
    }

    let response = fetch(&url).await?;
    let ctype = header(&response, "content-type");
    let name = parsed.path_segments().and_then(|s| s.last()).unwrap_or("").to_string();
    let lower_name = name.to_lowercase();

    let mut doc = if ctype.contains("pdf") || lower_name.ends_with(".pdf") {
        let bytes = response.bytes().await.map_err(|e| ImportError::new(format!("That link could not be read ({}).", e.without_url())))?;
        from_pdf(&bytes, &name)?
    } else if ctype.contains("epub") || lower_name.ends_with(".epub") {
        let bytes = response.bytes().await.map_err(|e| ImportError::new(format!("That link could not be read ({}).", e.without_url())))?;
        from_epub(&bytes, &name)?
    } else if ctype.starts_with("text/plain") {
        let text = response.text().await.unwrap_or_default();
        from_text(&text, &name, "txt")?
    } else {
        let html = response.text().await.unwrap_or_default();
        let title = {
            let t = page_title(&html);
            if t.is_empty() { host.clone() } else { t }
        };
        let author = meta_author(&html);
        let author_or_host = if author.is_empty() { host.trim_start_matches("www.").to_string() } else { author.clone() };

        // 1. readability-style main content (dense paragraph container)
        let mut blocks = match main_content_html(&html) {
            Some(fragment) => html_blocks(&fragment, &DropRules::default()),
            None => Vec::new(),
        };
        // 2. the whole document read normally (headings, paragraphs, lists)
        if text_chars(&blocks) < 200 {
            blocks = html_blocks(&html, &DropRules::default());
        }
        // 3. layout-table pages: split the densest container on blank lines
        if text_chars(&blocks) < 200 {
            let br = br_paragraph_blocks(&html, &DropRules::default());
            if br.len() > 1 && text_chars(&br) > 200 {
                blocks = br;
            }
        }
        let mut built = if blocks.is_empty() {
            from_html(html.as_bytes(), &title)?
        } else {
            Doc::new(title.clone(), DocKind::Url, blocks_to_chapters(blocks, &title))
        };
        built.kind = DocKind::Url;
        built.author = author_or_host;
        tidy_web(&mut built);
        if built.author.is_empty() {
            built.author = host.trim_start_matches("www.").to_string();
        }
        built
    };
    doc.source = url;
    Ok(doc)
}

/// Markdown that already arrived as markdown (used by tests and future feeds).
pub fn from_markdown_url(md: &str, title: &str, source: &str) -> ImportResult<Doc> {
    let mut doc = from_markdown(md, title)?;
    doc.kind = DocKind::Url;
    doc.source = source.to_string();
    tidy_web(&mut doc);
    Ok(doc)
}
