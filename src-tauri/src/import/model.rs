//! The import data model: the Rust twin of `ref-python/extract.py`'s dataclasses.
//!
//! A [`Doc`] is one imported book, article or post: title, author, kind, an
//! optional cover image and a list of chapters. A [`Chapter`] is a list of
//! [`Block`]s where the kind is a heading (`h`), paragraph (`p`) or quote (`q`).
//! Clutter that should be shown but not read (page numbers, running headers,
//! reference lists) is removed or flagged here so the player never has to guess.

use serde::{Deserialize, Serialize};

/// What a block is: `h` heading, `p` paragraph, `q` quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BlockKind {
    H,
    #[default]
    P,
    Q,
}

impl BlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockKind::H => "h",
            BlockKind::P => "p",
            BlockKind::Q => "q",
        }
    }
}

impl From<&str> for BlockKind {
    fn from(s: &str) -> Self {
        match s {
            "h" => BlockKind::H,
            "q" => BlockKind::Q,
            _ => BlockKind::P,
        }
    }
}

impl std::fmt::Display for BlockKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One speakable block of text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub kind: BlockKind,
    pub text: String,
    /// Shown dimmed, not read (reference lists, captions, endnote bodies).
    #[serde(default)]
    pub skip: bool,
    /// Podcast speaker index; `None` for a normal narrator.
    #[serde(default)]
    pub role: Option<u32>,
    /// Fish performance direction spoken before the text, never shown ("[curious]").
    #[serde(default)]
    pub cue: String,
}

impl Block {
    pub fn new(kind: BlockKind, text: impl Into<String>) -> Self {
        Block { kind, text: text.into(), skip: false, role: None, cue: String::new() }
    }

    pub fn p(text: impl Into<String>) -> Self {
        Block::new(BlockKind::P, text)
    }

    pub fn h(text: impl Into<String>) -> Self {
        Block::new(BlockKind::H, text)
    }

    pub fn q(text: impl Into<String>) -> Self {
        Block::new(BlockKind::Q, text)
    }

    pub fn skipped(mut self) -> Self {
        self.skip = true;
        self
    }

    pub fn skipped_if(mut self, skip: bool) -> Self {
        self.skip = skip;
        self
    }
}

/// A chapter: a title and its blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Chapter {
    pub title: String,
    #[serde(default)]
    pub blocks: Vec<Block>,
}

impl Chapter {
    pub fn new(title: impl Into<String>, blocks: Vec<Block>) -> Self {
        Chapter { title: title.into(), blocks }
    }
}

/// Where a document came from. Serialises as the Python `Doc.kind` strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DocKind {
    Epub,
    Pdf,
    Docx,
    #[default]
    Txt,
    Md,
    Html,
    Url,
    Image,
    Paste,
    Podcast,
}

impl DocKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DocKind::Epub => "epub",
            DocKind::Pdf => "pdf",
            DocKind::Docx => "docx",
            DocKind::Txt => "txt",
            DocKind::Md => "md",
            DocKind::Html => "html",
            DocKind::Url => "url",
            DocKind::Image => "image",
            DocKind::Paste => "paste",
            DocKind::Podcast => "podcast",
        }
    }
}

impl From<&str> for DocKind {
    fn from(s: &str) -> Self {
        match s {
            "epub" => DocKind::Epub,
            "pdf" => DocKind::Pdf,
            "docx" => DocKind::Docx,
            "md" => DocKind::Md,
            "html" => DocKind::Html,
            "url" => DocKind::Url,
            "image" => DocKind::Image,
            "paste" => DocKind::Paste,
            "podcast" => DocKind::Podcast,
            _ => DocKind::Txt,
        }
    }
}

impl std::fmt::Display for DocKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One imported document, ready for segmentation and speech.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doc {
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub kind: DocKind,
    #[serde(default)]
    pub source: String,
    /// Raw cover image bytes (jpg/png), if the importer found one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<Vec<u8>>,
    #[serde(default = "default_cover_ext")]
    pub cover_ext: String,
    #[serde(default)]
    pub chapters: Vec<Chapter>,
}

fn default_cover_ext() -> String {
    "jpg".to_string()
}

impl Default for Doc {
    fn default() -> Self {
        Doc {
            title: String::new(),
            author: String::new(),
            kind: DocKind::Txt,
            source: String::new(),
            cover: None,
            cover_ext: default_cover_ext(),
            chapters: Vec::new(),
        }
    }
}

impl Doc {
    pub fn new(title: impl Into<String>, kind: DocKind, chapters: Vec<Chapter>) -> Self {
        Doc { title: title.into(), kind, chapters, ..Doc::default() }
    }

    /// Total blocks across chapters.
    pub fn block_count(&self) -> usize {
        self.chapters.iter().map(|c| c.blocks.len()).sum()
    }

    /// True when at least one block is readable (not a heading, not skipped).
    pub fn has_readable_text(&self) -> bool {
        self.chapters
            .iter()
            .flat_map(|c| c.blocks.iter())
            .any(|b| b.kind != BlockKind::H && !b.skip && !b.text.trim().is_empty())
    }
}

/// The importer error, shown to the user as-is (the Python `ImportError_`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ImportError(pub String);

impl ImportError {
    pub fn new(message: impl Into<String>) -> Self {
        ImportError(message.into())
    }
}

impl From<&str> for ImportError {
    fn from(s: &str) -> Self {
        ImportError(s.to_string())
    }
}

impl From<String> for ImportError {
    fn from(s: String) -> Self {
        ImportError(s)
    }
}

pub type ImportResult<T> = Result<T, ImportError>;

/// Convenience: `import_err!("...")`.
#[macro_export]
macro_rules! import_err {
    ($($arg:tt)*) => { $crate::import::model::ImportError::new(format!($($arg)*)) };
}
