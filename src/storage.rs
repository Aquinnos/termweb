use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use url::Url;

use crate::engine::{Block, Page, Span};
use crate::sanitize::sanitize_inline;

pub const BOOKMARKS_PAGE_URL: &str = "termweb://bookmarks";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub title: String,
    pub url: Url,
}

#[derive(Debug)]
pub enum StorageError {
    NoDataDir,
    Io(io::Error),
    Corrupted { path: PathBuf, detail: String },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::NoDataDir => {
                write!(
                    f,
                    "Nie można ustalić katalogu danych (brak XDG_DATA_HOME i HOME)"
                )
            }
            StorageError::Io(err) => {
                write!(f, "Błąd zapisu/odczytu zakładek: {}", sanitize_inline(&err.to_string()))
            }
            StorageError::Corrupted { path, detail } => write!(
                f,
                "Uszkodzony plik zakładek ({}): {}",
                sanitize_inline(&path.display().to_string()),
                sanitize_inline(detail)
            ),
        }
    }
}

impl std::error::Error for StorageError {}

pub fn default_bookmarks_path() -> Result<PathBuf, StorageError> {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("termweb").join("bookmarks"));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("termweb")
            .join("bookmarks"));
    }
    Err(StorageError::NoDataDir)
}

/// Loads bookmarks from `path`.
///
/// A missing file yields an empty list. Any malformed JSON, wrong structure,
/// or non-http(s) URL is returned as `StorageError::Corrupted` rather than
/// silently resetting the file.
pub fn load_bookmarks(path: &Path) -> Result<Vec<Bookmark>, StorageError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(StorageError::Io(err)),
    };

    let root: Value = serde_json::from_slice(&bytes).map_err(|err| StorageError::Corrupted {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;

    let Some(entries) = root.as_array() else {
        return Err(StorageError::Corrupted {
            path: path.to_path_buf(),
            detail: "oczekiwano tablicy JSON".to_owned(),
        });
    };

    let mut bookmarks = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(StorageError::Corrupted {
                path: path.to_path_buf(),
                detail: format!("wpis #{idx} nie jest obiektem"),
            });
        };

        let Some(url_raw) = obj.get("url").and_then(Value::as_str) else {
            return Err(StorageError::Corrupted {
                path: path.to_path_buf(),
                detail: format!("wpis #{idx} nie ma poprawnego pola url"),
            });
        };
        let clean_url = sanitize_inline(url_raw);
        let url = Url::parse(clean_url.trim()).map_err(|err| StorageError::Corrupted {
            path: path.to_path_buf(),
            detail: format!("wpis #{idx} ma nieprawidłowy URL: {err}"),
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(StorageError::Corrupted {
                path: path.to_path_buf(),
                detail: format!(
                    "wpis #{idx} ma niedozwolony schemat URL: {}",
                    url.scheme()
                ),
            });
        }

        let Some(title_raw) = obj.get("title").and_then(Value::as_str) else {
            return Err(StorageError::Corrupted {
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

        bookmarks.push(Bookmark { title, url });
    }

    Ok(bookmarks)
}

/// Atomically writes `bookmarks` to `path` with mode `0600` on Unix.
pub fn save_bookmarks(path: &Path, bookmarks: &[Bookmark]) -> Result<(), StorageError> {
    let parent = path.parent().ok_or_else(|| {
        StorageError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ścieżka zakładek nie ma katalogu nadrzędnego",
        ))
    })?;
    fs::create_dir_all(parent).map_err(StorageError::Io)?;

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
    let mut encoded = serde_json::to_vec_pretty(&payload)
        .map_err(|err| StorageError::Io(io::Error::other(err)))?;
    encoded.push(b'\n');

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".bookmarks.tmp.{}.{seq}", std::process::id());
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
        return Err(StorageError::Io(err));
    }

    Ok(())
}

/// Builds a regular [`Page`] displaying all saved bookmarks as normal links.
pub fn build_bookmarks_page(bookmarks: &[Bookmark]) -> Page {
    let url = Url::parse(BOOKMARKS_PAGE_URL).expect("valid static bookmarks URL");
    let mut blocks = Vec::with_capacity(bookmarks.len() + 2);
    blocks.push(Block::Heading {
        level: 1,
        spans: vec![Span::Text("Zakładki".to_owned())],
    });

    if bookmarks.is_empty() {
        blocks.push(Block::Paragraph(vec![Span::Text(
            "Brak zakładek. Wciśnij 'b' na dowolnej stronie, aby ją zapisać.".to_owned(),
        )]));
    } else {
        blocks.push(Block::Paragraph(vec![Span::Text(
            "Enter otwiera zakładkę; 'd' na wybranym linku usuwa zakładkę.".to_owned(),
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
        title: "Zakładki".to_owned(),
        blocks,
        reader_blocks: None,
        forms: Vec::new(),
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
        let page = build_bookmarks_page(&items);
        assert_eq!(page.url.as_str(), BOOKMARKS_PAGE_URL);
        assert_eq!(page.title, "Zakładki");
        assert!(page.blocks.iter().any(|b| matches!(
            b,
            Block::ListItem { spans, .. }
                if matches!(spans.first(), Some(Span::Link { url, .. }) if url.as_str() == "https://www.rust-lang.org/")
        )));
    }
}
