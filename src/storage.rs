use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use url::Url;

use crate::engine::{Block, Page, Span};
use crate::i18n::{self, Language};
use crate::sanitize::sanitize_inline;

pub const BOOKMARKS_PAGE_URL: &str = "termweb://bookmarks";
pub const HISTORY_PAGE_URL: &str = "termweb://history";
pub const MAX_HISTORY_ENTRIES: usize = 500;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub title: String,
    pub url: Url,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecord {
    pub title: String,
    pub url: Url,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Bookmarks,
    History,
}

impl StorageKind {
    fn localized(self, lang: Language) -> &'static str {
        match (lang, self) {
            (Language::En, StorageKind::Bookmarks) => "bookmarks",
            (Language::En, StorageKind::History) => "history",
            (Language::Pl, StorageKind::Bookmarks) => "zakładek",
            (Language::Pl, StorageKind::History) => "historii",
        }
    }
}

#[derive(Debug)]
pub enum StorageError {
    NoDataDir,
    Io {
        kind: StorageKind,
        err: io::Error,
    },
    Corrupted {
        kind: StorageKind,
        path: PathBuf,
        detail: String,
    },
}

impl StorageError {
    pub fn localized(&self, lang: Language) -> String {
        match (lang, self) {
            (Language::En, StorageError::NoDataDir) => {
                "Cannot determine data directory (XDG_DATA_HOME and HOME are unset)".to_owned()
            }
            (Language::Pl, StorageError::NoDataDir) => {
                "Nie można ustalić katalogu danych (brak XDG_DATA_HOME i HOME)".to_owned()
            }
            (Language::En, StorageError::Io { kind, err }) => format!(
                "Failed to read/write {}: {}",
                kind.localized(lang),
                sanitize_inline(&err.to_string())
            ),
            (Language::Pl, StorageError::Io { kind, err }) => format!(
                "Błąd zapisu/odczytu {}: {}",
                kind.localized(lang),
                sanitize_inline(&err.to_string())
            ),
            (Language::En, StorageError::Corrupted { kind, path, detail }) => format!(
                "Corrupted {} file ({}): {}",
                kind.localized(lang),
                sanitize_inline(&path.display().to_string()),
                sanitize_inline(detail)
            ),
            (Language::Pl, StorageError::Corrupted { kind, path, detail }) => format!(
                "Uszkodzony plik {} ({}): {}",
                kind.localized(lang),
                sanitize_inline(&path.display().to_string()),
                sanitize_inline(detail)
            ),
        }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.localized(Language::En))
    }
}

impl std::error::Error for StorageError {}

fn default_data_file(filename: &str) -> Result<PathBuf, StorageError> {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("termweb").join(filename));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("termweb")
            .join(filename));
    }
    Err(StorageError::NoDataDir)
}

pub fn default_bookmarks_path() -> Result<PathBuf, StorageError> {
    default_data_file("bookmarks")
}

pub fn default_history_path() -> Result<PathBuf, StorageError> {
    default_data_file("history")
}

/// Returns a copy of `url` with any username/password userinfo stripped.
pub fn strip_url_userinfo(url: &Url) -> Url {
    let mut clean = url.clone();
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean
}

/// Loads bookmarks from `path`.
///
/// A missing file yields an empty list. Any malformed JSON, wrong structure,
/// or non-http(s) URL is returned as `StorageError::Corrupted` rather than
/// silently resetting the file.
pub fn load_bookmarks(path: &Path) -> Result<Vec<Bookmark>, StorageError> {
    let pairs = load_url_records(path, StorageKind::Bookmarks, false)?;
    Ok(pairs
        .into_iter()
        .map(|(title, url)| Bookmark { title, url })
        .collect())
}

/// Loads persistent browsing history from `path`.
///
/// A missing file yields an empty list. Any malformed JSON, wrong structure,
/// or non-http(s) URL is returned as `StorageError::Corrupted` rather than
/// silently resetting the file.
pub fn load_history(path: &Path) -> Result<Vec<HistoryRecord>, StorageError> {
    let pairs = load_url_records(path, StorageKind::History, true)?;
    Ok(pairs
        .into_iter()
        .map(|(title, url)| HistoryRecord { title, url })
        .collect())
}

fn load_url_records(
    path: &Path,
    kind: StorageKind,
    strip_userinfo: bool,
) -> Result<Vec<(String, Url)>, StorageError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(StorageError::Io { kind, err }),
    };

    let root: Value = serde_json::from_slice(&bytes).map_err(|err| StorageError::Corrupted {
        kind,
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;

    let Some(entries) = root.as_array() else {
        return Err(StorageError::Corrupted {
            kind,
            path: path.to_path_buf(),
            detail: "oczekiwano tablicy JSON".to_owned(),
        });
    };

    let mut records = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(StorageError::Corrupted {
                kind,
                path: path.to_path_buf(),
                detail: format!("wpis #{idx} nie jest obiektem"),
            });
        };

        let Some(url_raw) = obj.get("url").and_then(Value::as_str) else {
            return Err(StorageError::Corrupted {
                kind,
                path: path.to_path_buf(),
                detail: format!("wpis #{idx} nie ma poprawnego pola url"),
            });
        };
        let clean_url = sanitize_inline(url_raw);
        let parsed = Url::parse(clean_url.trim()).map_err(|err| StorageError::Corrupted {
            kind,
            path: path.to_path_buf(),
            detail: format!("wpis #{idx} ma nieprawidłowy URL: {err}"),
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(StorageError::Corrupted {
                kind,
                path: path.to_path_buf(),
                detail: format!(
                    "wpis #{idx} ma niedozwolony schemat URL: {}",
                    parsed.scheme()
                ),
            });
        }
        let url = if strip_userinfo {
            strip_url_userinfo(&parsed)
        } else {
            parsed
        };

        let Some(title_raw) = obj.get("title").and_then(Value::as_str) else {
            return Err(StorageError::Corrupted {
                kind,
                path: path.to_path_buf(),
                detail: format!("wpis #{idx} nie ma poprawnego pola title"),
            });
        };
        let clean_title = sanitize_inline(title_raw).trim().to_owned();
        let title = if clean_title.is_empty() {
            sanitize_inline(url.as_str())
        } else {
            clean_title
        };

        records.push((title, url));
    }

    Ok(records)
}

/// Atomically writes `bookmarks` to `path` with mode `0600` on Unix.
pub fn save_bookmarks(path: &Path, bookmarks: &[Bookmark]) -> Result<(), StorageError> {
    let payload: Vec<Value> = bookmarks
        .iter()
        .filter(|b| matches!(b.url.scheme(), "http" | "https"))
        .map(|b| {
            json!({
                "title": sanitize_inline(&b.title),
                "url": b.url.as_str(),
            })
        })
        .collect();
    save_json_atomic(path, StorageKind::Bookmarks, ".bookmarks.tmp", &payload)
}

/// Atomically writes persistent history entries to `path` with mode `0600` on Unix,
/// stripping URL userinfo and capping at [`MAX_HISTORY_ENTRIES`].
pub fn save_history(path: &Path, entries: &[HistoryRecord]) -> Result<(), StorageError> {
    let payload: Vec<Value> = entries
        .iter()
        .filter(|e| matches!(e.url.scheme(), "http" | "https"))
        .take(MAX_HISTORY_ENTRIES)
        .map(|e| {
            let clean_url = strip_url_userinfo(&e.url);
            json!({
                "title": sanitize_inline(&e.title),
                "url": clean_url.as_str(),
            })
        })
        .collect();
    save_json_atomic(path, StorageKind::History, ".history.tmp", &payload)
}

fn save_json_atomic(
    path: &Path,
    kind: StorageKind,
    tmp_prefix: &str,
    payload: &[Value],
) -> Result<(), StorageError> {
    let parent = path.parent().ok_or_else(|| StorageError::Io {
        kind,
        err: io::Error::new(
            io::ErrorKind::InvalidInput,
            "ścieżka pliku nie ma katalogu nadrzędnego",
        ),
    })?;
    fs::create_dir_all(parent).map_err(|err| StorageError::Io { kind, err })?;

    let mut encoded = serde_json::to_vec_pretty(payload).map_err(|err| StorageError::Io {
        kind,
        err: io::Error::other(err),
    })?;
    encoded.push(b'\n');

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{tmp_prefix}.{}.{seq}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }

        file.write_all(&encoded)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(StorageError::Io { kind, err });
    }

    Ok(())
}

/// Inserts a visited HTTP(S) page at the front of `entries` (deduplicated by stripped URL,
/// capped at [`MAX_HISTORY_ENTRIES`]). Returns `false` for non-HTTP(S) URLs.
pub fn record_history_visit(entries: &mut Vec<HistoryRecord>, url: &Url, raw_title: &str) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let clean_url = strip_url_userinfo(url);
    let had_userinfo = !url.username().is_empty() || url.password().is_some();
    let sanitized_title = sanitize_inline(raw_title).trim().to_owned();
    let raw_url_inline = sanitize_inline(url.as_str());
    let title = if sanitized_title.is_empty() || (had_userinfo && sanitized_title == raw_url_inline)
    {
        sanitize_inline(clean_url.as_str())
    } else {
        sanitized_title
    };

    entries.retain(|e| e.url != clean_url);
    entries.insert(
        0,
        HistoryRecord {
            title,
            url: clean_url,
        },
    );
    entries.truncate(MAX_HISTORY_ENTRIES);
    true
}

/// Builds a regular [`Page`] displaying persistent browsing history as normal links.
pub fn build_history_page(entries: &[HistoryRecord], lang: Language) -> Page {
    let t = i18n::strings(lang);
    let url = Url::parse(HISTORY_PAGE_URL).expect("valid static history URL");
    let mut blocks = Vec::with_capacity(entries.len() + 2);
    blocks.push(Block::Heading {
        level: 1,
        spans: vec![Span::Text(t.history_title.to_owned())],
    });

    if entries.is_empty() {
        blocks.push(Block::Paragraph(vec![Span::Text(
            t.history_empty.to_owned(),
        )]));
    } else {
        blocks.push(Block::Paragraph(vec![Span::Text(
            t.history_hint.to_owned(),
        )]));
        for (idx, item) in entries.iter().enumerate() {
            let label = format!(
                "{} ({})",
                sanitize_inline(&item.title),
                sanitize_inline(item.url.as_str())
            );
            blocks.push(Block::ListItem {
                depth: 0,
                marker: format!("{}.", idx + 1),
                spans: vec![Span::Link {
                    text: label,
                    url: item.url.clone(),
                }],
            });
        }
    }

    Page {
        url,
        title: t.history_title.to_owned(),
        blocks,
        reader_blocks: None,
        forms: Vec::new(),
        snapshot_id: None,
    }
}

/// Builds a regular [`Page`] displaying all saved bookmarks as normal links.
pub fn build_bookmarks_page(bookmarks: &[Bookmark], lang: Language) -> Page {
    let t = i18n::strings(lang);
    let url = Url::parse(BOOKMARKS_PAGE_URL).expect("valid static bookmarks URL");
    let mut blocks = Vec::with_capacity(bookmarks.len() + 2);
    blocks.push(Block::Heading {
        level: 1,
        spans: vec![Span::Text(t.bookmarks_title.to_owned())],
    });

    if bookmarks.is_empty() {
        blocks.push(Block::Paragraph(vec![Span::Text(
            t.bookmarks_empty.to_owned(),
        )]));
    } else {
        blocks.push(Block::Paragraph(vec![Span::Text(
            t.bookmarks_hint.to_owned(),
        )]));
        for (idx, bm) in bookmarks.iter().enumerate() {
            let label = format!(
                "{} ({})",
                sanitize_inline(&bm.title),
                sanitize_inline(bm.url.as_str())
            );
            blocks.push(Block::ListItem {
                depth: 0,
                marker: format!("{}.", idx + 1),
                spans: vec![Span::Link {
                    text: label,
                    url: bm.url.clone(),
                }],
            });
        }
    }

    Page {
        url,
        title: t.bookmarks_title.to_owned(),
        blocks,
        reader_blocks: None,
        forms: Vec::new(),
        snapshot_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "termweb-storage-test-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_loads_as_empty_vec() {
        let dir = temp_dir("missing");
        let path = dir.join("bookmarks");
        assert_eq!(load_bookmarks(&path).unwrap(), Vec::new());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_atomically_with_0600_and_sanitizes_on_load() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("sub").join("bookmarks");

        let items = vec![
            Bookmark {
                title: "Rust\nLang\x1b[31m".to_owned(),
                url: Url::parse("https://www.rust-lang.org/").unwrap(),
            },
            Bookmark {
                title: "Example".to_owned(),
                url: Url::parse("http://example.com/path").unwrap(),
            },
        ];

        save_bookmarks(&path, &items).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_bookmarks(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].title, "Rust Lang[31m");
        assert_eq!(loaded[0].url.as_str(), "https://www.rust-lang.org/");
        assert_eq!(loaded[1].title, "Example");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_or_disallowed_scheme_returns_error_instead_of_resetting() {
        let dir = temp_dir("corrupt");
        let path = dir.join("bookmarks");

        fs::write(&path, b"{not valid json").unwrap();
        assert!(matches!(
            load_bookmarks(&path),
            Err(StorageError::Corrupted { .. })
        ));

        fs::write(&path, b"").unwrap();
        assert!(matches!(
            load_bookmarks(&path),
            Err(StorageError::Corrupted { .. })
        ));

        fs::write(
            &path,
            br#"[{"title": "Evil", "url": "file:///etc/passwd"}]"#,
        )
        .unwrap();
        assert!(matches!(
            load_bookmarks(&path),
            Err(StorageError::Corrupted { .. })
        ));

        fs::write(
            &path,
            br#"[{"title": "JS", "url": "javascript:alert(1)"}]"#,
        )
        .unwrap();
        assert!(matches!(
            load_bookmarks(&path),
            Err(StorageError::Corrupted { .. })
        ));

        // File must still contain the original data (not wiped).
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("javascript:alert(1)"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_bookmarks_page_with_links() {
        let items = vec![Bookmark {
            title: "Rust".to_owned(),
            url: Url::parse("https://www.rust-lang.org/").unwrap(),
        }];
        let page = build_bookmarks_page(&items, Language::En);
        assert_eq!(page.url.as_str(), BOOKMARKS_PAGE_URL);
        assert_eq!(page.title, "Bookmarks");
        assert!(page.blocks.iter().any(|b| matches!(
            b,
            Block::ListItem { spans, .. }
                if matches!(spans.first(), Some(Span::Link { url, .. }) if url.as_str() == "https://www.rust-lang.org/")
        )));
    }

    #[test]
    fn history_roundtrip_strips_userinfo_caps_limit_and_detects_corruption() {
        let dir = temp_dir("history");
        let path = dir.join("history");

        assert_eq!(load_history(&path).unwrap(), Vec::new());

        let mut entries = Vec::new();
        // Internal URLs must not be recorded.
        assert!(!record_history_visit(
            &mut entries,
            &Url::parse("termweb://help").unwrap(),
            "Pomoc"
        ));

        // Userinfo must be stripped from URL and fallback title.
        let with_creds = Url::parse("https://alice:secret@example.com/private").unwrap();
        assert!(record_history_visit(
            &mut entries,
            &with_creds,
            with_creds.as_str()
        ));
        assert_eq!(entries[0].url.as_str(), "https://example.com/private");
        assert!(!entries[0].title.contains("secret"));
        assert!(!entries[0].title.contains("alice"));

        // Cap at MAX_HISTORY_ENTRIES.
        for i in 0..(MAX_HISTORY_ENTRIES + 25) {
            let u = Url::parse(&format!("https://example.com/page/{i}")).unwrap();
            assert!(record_history_visit(&mut entries, &u, &format!("Strona {i}")));
        }
        assert_eq!(entries.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(
            entries[0].url.as_str(),
            format!("https://example.com/page/{}", MAX_HISTORY_ENTRIES + 24)
        );

        save_history(&path, &entries).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_history(&path).unwrap();
        assert_eq!(loaded.len(), MAX_HISTORY_ENTRIES);

        let page = build_history_page(&loaded[..2], Language::Pl);
        assert_eq!(page.url.as_str(), HISTORY_PAGE_URL);
        assert_eq!(page.title, "Historia");

        // Corrupted history file returns error and is not wiped.
        fs::write(&path, b"not-json").unwrap();
        let err = load_history(&path).unwrap_err();
        assert!(err.localized(Language::Pl).contains("Uszkodzony plik historii"));
        assert!(err.localized(Language::En).contains("Corrupted history file"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "not-json");

        let _ = fs::remove_dir_all(&dir);
    }
}
