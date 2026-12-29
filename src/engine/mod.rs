pub mod firefox;
pub mod static_html;

use std::fmt;
use url::Url;

use crate::net::NetError;
use crate::sanitize::sanitize_inline;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    Text(String),
    Link { text: String, url: Url },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: u8,
        spans: Vec<Span>,
    },
    Paragraph(Vec<Span>),
    ListItem {
        depth: u8,
        marker: String,
        spans: Vec<Span>,
    },
    Preformatted(String),
    Image {
        alt: String,
        url: Url,
    },
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub url: Url,
    pub title: String,
    pub blocks: Vec<Block>,
}

#[derive(Debug)]
pub enum EngineError {
    Net(NetError),
    Browser(String),
    #[allow(dead_code)] // Reserved for engine-specific parse errors.
    Parse(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Net(err) => write!(f, "{err}"),
            EngineError::Browser(msg) => write!(f, "Firefox: {}", sanitize_inline(msg)),
            EngineError::Parse(msg) => write!(f, "Błąd parsowania strony: {}", sanitize_inline(msg)),
        }
    }
}

impl std::error::Error for EngineError {}

impl From<NetError> for EngineError {
    fn from(err: NetError) -> Self {
        EngineError::Net(err)
    }
}

pub trait Engine: Send + Sync {
    fn load(&self, url: &Url) -> Result<Page, EngineError>;
}
