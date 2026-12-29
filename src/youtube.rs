use std::fmt;
use std::io;
use std::process::Command;

use serde_json::Value;
use url::Url;

use crate::engine::{Block, Page, Span};
use crate::i18n::{self, Language};
use crate::sanitize::sanitize_inline;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Video {
    pub title: String,
    pub url: Url,
    pub channel: Option<String>,
    pub duration_secs: Option<u64>,
}

#[derive(Debug)]
pub enum YoutubeError {
    EmptyQuery,
    YtDlpNotFound,
    Io(io::Error),
    CommandFailed {
        code: Option<i32>,
        detail: Option<String>,
    },
    Parse(String),
}

impl YoutubeError {
    pub fn localized(&self, lang: Language) -> String {
        match (lang, self) {
            (Language::En, YoutubeError::EmptyQuery) => {
                "YouTube search query cannot be empty".to_owned()
            }
            (Language::Pl, YoutubeError::EmptyQuery) => {
                "Zapytanie wyszukiwania YouTube nie może być puste".to_owned()
            }
            (Language::En, YoutubeError::YtDlpNotFound) => "yt-dlp not found in PATH".to_owned(),
            (Language::Pl, YoutubeError::YtDlpNotFound) => {
                "Nie znaleziono programu yt-dlp w PATH".to_owned()
            }
            (Language::En, YoutubeError::Io(err)) => format!(
                "Failed to launch yt-dlp: {}",
                sanitize_inline(&err.to_string())
            ),
            (Language::Pl, YoutubeError::Io(err)) => format!(
                "Nie udało się uruchomić yt-dlp: {}",
                sanitize_inline(&err.to_string())
            ),
            (Language::En, YoutubeError::CommandFailed { code, detail }) => {
                let mut msg = match code {
                    Some(c) => format!("yt-dlp exited with error (code {c})"),
                    None => "yt-dlp was terminated by signal".to_owned(),
                };
                if let Some(line) = detail {
                    msg.push_str(&format!(": {line}"));
                }
                msg
            }
            (Language::Pl, YoutubeError::CommandFailed { code, detail }) => {
                let mut msg = match code {
                    Some(c) => format!("yt-dlp zakończył się błędem (kod {c})"),
                    None => "yt-dlp został przerwany sygnałem".to_owned(),
                };
                if let Some(line) = detail {
                    msg.push_str(&format!(": {line}"));
                }
                msg
            }
            (Language::En, YoutubeError::Parse(msg)) => format!(
                "Failed to parse yt-dlp output: {}",
                sanitize_inline(msg)
            ),
            (Language::Pl, YoutubeError::Parse(msg)) => format!(
                "Nie udało się odczytać wyników z yt-dlp: {}",
                sanitize_inline(msg)
            ),
        }
    }
}

impl fmt::Display for YoutubeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.localized(Language::En))
    }
}

impl std::error::Error for YoutubeError {}

pub fn search(query: &str) -> Result<Vec<Video>, YoutubeError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(YoutubeError::EmptyQuery);
    }

    let search_spec = format!("ytsearch20:{trimmed}");
    let output = Command::new("yt-dlp")
        .args([
            "--flat-playlist",
            "-J",
            "--no-warnings",
            "--socket-timeout",
            "20",
            "--",
            &search_spec,
        ])
        .output()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                YoutubeError::YtDlpNotFound
            } else {
                YoutubeError::Io(err)
            }
        })?;

    if !output.status.success() {
        return Err(YoutubeError::CommandFailed {
            code: output.status.code(),
            detail: last_sanitized_line(&output.stderr),
        });
    }

    parse_search_json(&output.stdout)
}

pub fn is_youtube_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    )
}

/// Returns true only for direct YouTube video URLs (`watch?v=`, `youtu.be/<id>`,
/// `/shorts/<id>`, `/live/<id>`). Other YouTube URLs load as regular web pages.
pub fn is_youtube_video_url(url: &Url) -> bool {
    if !is_youtube_url(url) {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();

    let mut segments = url.path_segments().into_iter().flatten().filter(|s| !s.is_empty());

    if host == "youtu.be" {
        return segments.next().is_some();
    }

    match segments.next() {
        Some("watch") => url
            .query_pairs()
            .any(|(k, v)| k == "v" && !v.trim().is_empty()),
        Some("shorts" | "live") => segments.next().is_some(),
        _ => false,
    }
}

/// Builds a regular [`Page`] from YouTube search results so link numbering,
/// Tab navigation, and browser history work out of the box.
pub fn build_results_page(query: &str, videos: &[Video], lang: Language) -> Page {
    let t = i18n::strings(lang);
    let clean_query = sanitize_inline(query.trim());
    let title = format!("YouTube: {clean_query}");
    let url = Url::parse_with_params(
        "https://www.youtube.com/results",
        &[("search_query", query.trim())],
    )
    .unwrap_or_else(|_| Url::parse("https://www.youtube.com/results").expect("valid static URL"));

    let mut blocks = Vec::with_capacity(videos.len() + 1);
    blocks.push(Block::Heading {
        level: 1,
        spans: vec![Span::Text(title.clone())],
    });

    if videos.is_empty() {
        blocks.push(Block::Paragraph(vec![Span::Text(
            t.yt_no_results.to_owned(),
        )]));
    } else {
        for (idx, video) in videos.iter().enumerate() {
            let label = format_video_label(video);
            blocks.push(Block::ListItem {
                depth: 0,
                marker: format!("{}.", idx + 1),
                spans: vec![Span::Link {
                    text: label,
                    url: video.url.clone(),
                }],
            });
        }
    }

    Page {
        url,
        title,
        blocks,
        reader_blocks: None,
        forms: Vec::new(),
        snapshot_id: None,
    }
}

fn format_video_label(video: &Video) -> String {
    let title = sanitize_inline(&video.title);
    let channel = video
        .channel
        .as_deref()
        .map(sanitize_inline)
        .filter(|s| !s.is_empty());
    let duration = video.duration_secs.map(format_duration);

    match (channel, duration) {
        (Some(ch), Some(dur)) => format!("{title} ({ch}, {dur})"),
        (Some(ch), None) => format!("{title} ({ch})"),
        (None, Some(dur)) => format!("{title} ({dur})"),
        (None, None) => title,
    }
}

fn format_duration(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn parse_search_json(json: &[u8]) -> Result<Vec<Video>, YoutubeError> {
    let root: Value =
        serde_json::from_slice(json).map_err(|err| YoutubeError::Parse(err.to_string()))?;

    let Some(entries_val) = root.get("entries") else {
        return Err(YoutubeError::Parse("brak pola entries".to_owned()));
    };

    if entries_val.is_null() {
        return Ok(Vec::new());
    }

    let Some(entries) = entries_val.as_array() else {
        return Err(YoutubeError::Parse(
            "pole entries nie jest tablicą".to_owned(),
        ));
    };

    let mut videos = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(url_str) = entry
            .get("url")
            .or_else(|| entry.get("webpage_url"))
            .and_then(Value::as_str)
        else {
            continue;
        };

        let Ok(url) = Url::parse(url_str) else {
            continue;
        };

        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }

        let title = entry
            .get("title")
            .and_then(Value::as_str)
            .map(sanitize_inline)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sanitize_inline(url.as_str()));

        let channel = entry
            .get("channel")
            .or_else(|| entry.get("uploader"))
            .and_then(Value::as_str)
            .map(sanitize_inline)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let duration_secs = entry.get("duration").and_then(parse_duration_secs);

        videos.push(Video {
            title,
            url,
            channel,
            duration_secs,
        });
    }

    Ok(videos)
}

fn parse_duration_secs(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|d| d.is_finite() && *d >= 0.0)
            .map(|d| d.round() as u64)
    })
}

fn last_sanitized_line(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .rev()
        .map(|line| sanitize_inline(line).trim().to_owned())
        .find(|line| !line.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_search_json_fixture_and_filters_schemes() {
        let fixture = br#"{
            "_type": "playlist",
            "entries": [
                {
                    "title": "Rust\tIntro\n\u001b[31mLive\u001b[0m",
                    "url": "https://www.youtube.com/watch?v=abc123",
                    "channel": "Rust\u001b[2J Channel",
                    "duration": 305
                },
                {
                    "title": "Float Duration",
                    "webpage_url": "http://youtu.be/xyz789",
                    "uploader": "Uploader Name",
                    "duration": 42.6
                },
                {
                    "title": "Livestream",
                    "url": "https://www.youtube.com/watch?v=live1",
                    "channel": null,
                    "duration": null
                },
                {
                    "title": "Local File Attack",
                    "url": "file:///etc/passwd",
                    "channel": "Bad"
                },
                {
                    "title": "Javascript URL",
                    "url": "javascript:alert(1)"
                },
                {
                    "title": "Relative ID Only",
                    "url": "not-a-url"
                }
            ]
        }"#;

        let videos = parse_search_json(fixture).expect("fixture should parse");
        assert_eq!(videos.len(), 3);

        assert_eq!(videos[0].title, "Rust Intro [31mLive[0m");
        assert_eq!(
            videos[0].url.as_str(),
            "https://www.youtube.com/watch?v=abc123"
        );
        assert_eq!(videos[0].channel.as_deref(), Some("Rust[2J Channel"));
        assert_eq!(videos[0].duration_secs, Some(305));

        assert_eq!(videos[1].title, "Float Duration");
        assert_eq!(videos[1].url.as_str(), "http://youtu.be/xyz789");
        assert_eq!(videos[1].channel.as_deref(), Some("Uploader Name"));
        assert_eq!(videos[1].duration_secs, Some(43));

        assert_eq!(videos[2].title, "Livestream");
        assert_eq!(videos[2].channel, None);
        assert_eq!(videos[2].duration_secs, None);
    }

    #[test]
    fn rejects_invalid_json_and_missing_entries() {
        assert!(matches!(
            parse_search_json(b"{not json"),
            Err(YoutubeError::Parse(_))
        ));
        assert!(matches!(
            parse_search_json(br#"{"id": "x"}"#),
            Err(YoutubeError::Parse(_))
        ));
        assert_eq!(
            parse_search_json(br#"{"entries": null}"#).expect("null entries is empty"),
            Vec::new()
        );
    }

    #[test]
    fn rejects_empty_query() {
        assert!(matches!(search("   "), Err(YoutubeError::EmptyQuery)));
    }

    #[test]
    fn extracts_last_sanitized_stderr_line() {
        let stderr = b"WARNING: first line\nERROR: \x1b[31mnetwork\ttimeout\x1b[0m\n   \n";
        assert_eq!(
            last_sanitized_line(stderr).as_deref(),
            Some("ERROR: [31mnetwork timeout[0m")
        );
        assert_eq!(last_sanitized_line(b"  \n\t\n"), None);
    }

    #[test]
    fn identifies_youtube_urls() {
        assert!(is_youtube_url(
            &Url::parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap()
        ));
        assert!(is_youtube_url(
            &Url::parse("https://youtu.be/dQw4w9WgXcQ").unwrap()
        ));
        assert!(is_youtube_url(
            &Url::parse("https://MUSIC.YOUTUBE.COM/watch?v=abc").unwrap()
        ));
        assert!(!is_youtube_url(
            &Url::parse("https://example.com/watch?v=abc").unwrap()
        ));
    }

    #[test]
    fn distinguishes_youtube_video_urls_from_other_youtube_pages() {
        for video_url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=abc123&t=30s",
            "https://music.youtube.com/watch?v=abc123",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/abc123",
            "https://www.youtube.com/live/xyz789",
        ] {
            let url = Url::parse(video_url).unwrap();
            assert!(is_youtube_video_url(&url), "expected video URL: {video_url}");
        }

        for page_url in [
            "https://www.youtube.com/",
            "https://www.youtube.com/results?search_query=rust",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/watch?v=",
            "https://www.youtube.com/shorts/",
            "https://www.youtube.com/live/",
            "https://www.youtube.com/@rustlang",
            "https://www.youtube.com/playlist?list=PL123",
            "https://youtu.be/",
            "https://example.com/watch?v=dQw4w9WgXcQ",
        ] {
            let url = Url::parse(page_url).unwrap();
            assert!(!is_youtube_video_url(&url), "expected non-video URL: {page_url}");
        }
    }

    #[test]
    fn builds_results_page_with_heading_and_formatted_video_links() {
        let videos = vec![
            Video {
                title: "Rust Basics".to_owned(),
                url: Url::parse("https://www.youtube.com/watch?v=aaa").unwrap(),
                channel: Some("Rustacean".to_owned()),
                duration_secs: Some(125),
            },
            Video {
                title: "Long Talk".to_owned(),
                url: Url::parse("https://www.youtube.com/watch?v=bbb").unwrap(),
                channel: Some("Conf".to_owned()),
                duration_secs: Some(3665),
            },
            Video {
                title: "Live Stream".to_owned(),
                url: Url::parse("https://www.youtube.com/live/ccc").unwrap(),
                channel: None,
                duration_secs: None,
            },
        ];

        let page = build_results_page("rust", &videos, Language::En);
        assert_eq!(page.title, "YouTube: rust");
        assert_eq!(page.url.as_str(), "https://www.youtube.com/results?search_query=rust");
        assert_eq!(page.blocks.len(), 4);

        assert_eq!(
            page.blocks[0],
            Block::Heading {
                level: 1,
                spans: vec![Span::Text("YouTube: rust".to_owned())],
            }
        );
        assert_eq!(
            page.blocks[1],
            Block::ListItem {
                depth: 0,
                marker: "1.".to_owned(),
                spans: vec![Span::Link {
                    text: "Rust Basics (Rustacean, 2:05)".to_owned(),
                    url: Url::parse("https://www.youtube.com/watch?v=aaa").unwrap(),
                }],
            }
        );
        assert_eq!(
            page.blocks[2],
            Block::ListItem {
                depth: 0,
                marker: "2.".to_owned(),
                spans: vec![Span::Link {
                    text: "Long Talk (Conf, 1:01:05)".to_owned(),
                    url: Url::parse("https://www.youtube.com/watch?v=bbb").unwrap(),
                }],
            }
        );
        assert_eq!(
            page.blocks[3],
            Block::ListItem {
                depth: 0,
                marker: "3.".to_owned(),
                spans: vec![Span::Link {
                    text: "Live Stream".to_owned(),
                    url: Url::parse("https://www.youtube.com/live/ccc").unwrap(),
                }],
            }
        );

        let empty_page = build_results_page("nothing", &[], Language::En);
        assert_eq!(empty_page.blocks.len(), 2);
    }

    #[test]
    #[ignore]
    fn live_youtube_search_matches_expected_json_format() {
        let results = search("rust programming").expect("live yt-dlp search should succeed");
        assert!(!results.is_empty(), "expected at least one search result");
        for video in &results {
            assert!(matches!(video.url.scheme(), "http" | "https"));
            assert!(!video.title.is_empty());
        }
    }
}
