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
use super::html::{
    blocks_to_chapters, br_paragraph_blocks_doc, element_blocks, from_html, html_blocks_doc, DropRules,
};
use super::model::{Block, BlockKind, Chapter, Doc, DocKind, ImportError, ImportResult};
use super::net::{
    check_url, check_url_dns, is_host_or_sub, read_bytes_limited, read_text_limited, safe_redirect_policy,
    MAX_BOOK_BYTES, MAX_WEB_BYTES,
};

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
        .redirect(safe_redirect_policy())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("http client")
});

pub(crate) fn user_agent(url: &str) -> &'static str {
    let host = Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.to_lowercase())).unwrap_or_default();
    if POLITE_HOSTS.iter().any(|p| is_host_or_sub(&host, p)) {
        BOT_UA
    } else {
        UA
    }
}

pub(crate) async fn fetch(url: &str) -> ImportResult<reqwest::Response> {
    let parsed = check_url(url).map_err(ImportError::new)?;
    check_url_dns(&parsed).await.map_err(ImportError::new)?;
    let response = CLIENT
        .get(parsed)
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
    if user.is_empty() || user == "." || user == ".." || !user.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(ImportError::new("That X link has no valid account name."));
    }
    let sid = caps[2].to_string();
    let response = fetch(&format!("https://api.fxtwitter.com/{user}/status/{sid}")).await?;
    let raw_json = read_text_limited(response, MAX_WEB_BYTES).await.map_err(ImportError::new)?;
    let body: serde_json::Value = serde_json::from_str(&raw_json)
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
                    let c = clean(text);
                    if !c.is_empty() {
                        paras.push(c);
                    }
                }
            }
        }
    }
    let text = tweet.get("text").and_then(|t| t.as_str()).unwrap_or("");
    let mut from_text: Vec<String> = PARA_SPLIT.split(text).map(clean).filter(|p| !p.is_empty()).collect();
    from_text.extend(paras);
    let mut paras = from_text;
    if let Some(quote) = tweet.get("quote") {
        if let Some(qtext) = quote.get("text").and_then(|t| t.as_str()).map(clean).filter(|s| !s.is_empty()) {
            let qauthor = quote
                .get("author")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
                .map(clean)
                .unwrap_or_default();
            let line = if qauthor.is_empty() {
                format!("Quote: {qtext}")
            } else {
                format!("Quoting {qauthor}: {qtext}")
            };
            paras.push(line);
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
// Match genuine HTML tags without eating prose/math comparisons like `a <b and c> d`.
static TIDY_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"</?(?:p|br|div|span|a|em|strong|b|i|u|sub|sup|small|code|pre|img|hr|h[1-6]|ul|ol|li|table|tr|td|th|blockquote|figure|figcaption|section|article|aside|header|footer|nav|font|mark|cite|abbr|time|del|ins)(?:\s+[A-Za-z_:][A-Za-z0-9:._-]*\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'=<>`]+))*\s*/?>"#).unwrap()
});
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

static P_SEL: LazyLock<scraper::Selector> = LazyLock::new(|| scraper::Selector::parse("p").expect("selector"));
static TITLE_SEL: LazyLock<scraper::Selector> = LazyLock::new(|| scraper::Selector::parse("title").expect("selector"));
static AUTHOR_SEL: LazyLock<scraper::Selector> =
    LazyLock::new(|| scraper::Selector::parse("meta[name=author], meta[property='og:site_name']").expect("selector"));

/// Readability-style main content: the most specific semantic/paragraph container carrying
/// at least 200 chars of paragraph text (excluding `<body>` so `<article>`/`<main>` win).
fn main_content_blocks(soup: &Html, rules: &DropRules) -> Vec<Block> {
    let mut best: Option<(u8, usize, ego_tree::NodeRef<'_, scraper::Node>)> = None;
    for node in soup.tree.root().descendants() {
        let Some(el) = ElementRef::wrap(node) else { continue };
        let name = el.value().name();
        let rank: u8 = match name {
            "article" => 2,
            "main" => 2,
            "section" | "div" => 1,
            _ => continue,
        };
        if rules.drops_element(&el) {
            continue;
        }
        let mut total = 0usize;
        for p in el.select(&P_SEL) {
            total += p.text().map(|s| s.chars().count()).sum::<usize>();
        }
        if total < 200 {
            continue;
        }
        let better = match best {
            None => true,
            // Prefer semantic `<article>`/`<main>` over wrapper `<div>`s, and among equal
            // ranks prefer the deeper/tighter container that retains >= 85% of the text.
            Some((br, blen, _)) => {
                (rank > br && total * 100 >= blen * 60)
                    || (rank == br && total > blen)
                    || (rank == br && total * 100 >= blen * 85)
            }
        };
        if better {
            best = Some((rank, total, node));
        }
    }
    best.map(|(_, _, node)| element_blocks(&node, rules)).unwrap_or_default()
}

fn page_title_doc(soup: &Html) -> String {
    soup.select(&TITLE_SEL).next().map(|e| clean(&e.text().collect::<String>())).unwrap_or_default()
}

fn meta_author_doc(soup: &Html) -> String {
    soup.select(&AUTHOR_SEL)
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
    let parsed = check_url(&url).map_err(ImportError::new)?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if is_host_or_sub(&host, "x.com") || is_host_or_sub(&host, "twitter.com") {
        return from_x(&url).await;
    }

    let response = fetch(&url).await?;
    let ctype = header(&response, "content-type");
    let name = parsed.path_segments().and_then(|s| s.last()).unwrap_or("").to_string();
    let lower_name = name.to_lowercase();

    let mut doc = if ctype.contains("pdf") || lower_name.ends_with(".pdf") {
        let bytes = read_bytes_limited(response, MAX_BOOK_BYTES).await.map_err(ImportError::new)?;
        from_pdf(&bytes, &name)?
    } else if ctype.contains("epub") || lower_name.ends_with(".epub") {
        let bytes = read_bytes_limited(response, MAX_BOOK_BYTES).await.map_err(ImportError::new)?;
        from_epub(&bytes, &name)?
    } else if ctype.starts_with("text/plain") {
        let text = read_text_limited(response, MAX_WEB_BYTES).await.map_err(ImportError::new)?;
        from_text(&text, &name, "txt")?
    } else {
        let raw_bytes = read_bytes_limited(response, MAX_WEB_BYTES).await.map_err(ImportError::new)?;
        let html = super::html::decode_html(&raw_bytes);
        let soup = Html::parse_document(&html);
        let title = {
            let t = page_title_doc(&soup);
            if t.is_empty() { host.clone() } else { t }
        };
        let author = meta_author_doc(&soup);
        let author_or_host = if author.is_empty() { host.trim_start_matches("www.").to_string() } else { author.clone() };
        let rules = DropRules::default();

        // 1. readability-style main content (dense semantic/paragraph container, never raw <body>)
        let mut blocks = main_content_blocks(&soup, &rules);
        // 2. the whole document read normally (headings, paragraphs, lists)
        if text_chars(&blocks) < 200 {
            blocks = html_blocks_doc(&soup, &rules);
        }
        // 3. layout-table pages: split the densest container on blank lines
        if text_chars(&blocks) < 200 {
            let br = br_paragraph_blocks_doc(&soup, &rules);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_content_prefers_article_over_body_chrome() {
        let html = r#"<html><body>
            <div class="sidebar"><p>Subscribe today for newsletters and site navigation links.</p></div>
            <article>
                <h1>The Harbor</h1>
                <p>The lantern flickered along the wet stone pier while the tide crept inward across the pilings and the old wooden skiffs creaked gently against their mooring ropes in the dark.</p>
                <p>No one had crossed the channel since October, yet a single bell rang three times from the headland as the mist began to lift over the outer breakwater.</p>
            </article>
        </body></html>"#;
        let soup = Html::parse_document(html);
        let blocks = main_content_blocks(&soup, &DropRules::default());
        let joined: String = blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("The lantern flickered"));
        assert!(!joined.contains("Subscribe today"), "sidebar leaked into article: {joined}");
    }

    #[test]
    fn tidy_web_preserves_math_inequalities() {
        let mut doc = Doc::new(
            "Math",
            DocKind::Url,
            vec![Chapter::new("Math", vec![Block::p("When a <b and c> d, we write <em>true</em>.")])],
        );
        tidy_web(&mut doc);
        let text = &doc.chapters[0].blocks[0].text;
        assert!(text.contains("a <b and c> d"), "math expression was stripped: {text}");
        assert!(!text.contains("<em>"), "HTML tag survived: {text}");
    }
}
