use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cookie_store::{CookieStore, RawCookie};
use encoding_rs::Encoding;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, LOCATION};
use reqwest::redirect::Policy;
use url::{Url, form_urlencoded};

use crate::engine::{FormMethod, FormRequest};
use crate::i18n::Language;
use crate::sanitize::sanitize_inline;

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REDIRECTS: usize = 10;
pub(crate) const MAX_BODY_BYTES: usize = 5 * 1024 * 1024; // 5 MiB after decompression
pub const MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024; // 100 MiB streaming download cap
const DOWNLOAD_CHUNK_BYTES: usize = 16 * 1024;
const META_CHARSET_PRESCAN_BYTES: usize = 1024;
pub const DEFAULT_SEARCH_TEMPLATE: &str = "https://lite.duckduckgo.com/lite/?q={}";
pub const SEARCH_ENV_VAR: &str = "TERMWEB_SEARCH";

static COOKIE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOffer {
    pub url: Url,
    pub filename: String,
    pub content_length: Option<u64>,
    pub content_type: String,
}

#[derive(Debug)]
pub enum NetError {
    InvalidUrl(String),
    UnsupportedScheme(String),
    Http(String),
    HttpStatus { status: u16, url: Url },
    TooManyRedirects,
    CrossOriginPostRedirect { from: String, to: String },
    InsecurePasswordRedirect(String),
    DuckDuckGoChallenge,
    InvalidSearchTemplate(String),
    UnsupportedContentType(String),
    DownloadRequired(Box<DownloadOffer>),
    DownloadCancelled,
    DownloadTooLarge { limit_bytes: u64 },
    NoDownloadDir,
    ResponseTooLarge { limit_bytes: usize },
    NoDataDir,
    CorruptedCookies { path: PathBuf, detail: String },
    Io(io::Error),
}

impl NetError {
    pub fn localized(&self, lang: Language) -> String {
        match (lang, self) {
            (Language::En, NetError::InvalidUrl(msg)) => {
                format!("Invalid URL: {}", sanitize_inline(msg))
            }
            (Language::Pl, NetError::InvalidUrl(msg)) => {
                format!("Nieprawidłowy adres URL: {}", sanitize_inline(msg))
            }
            (Language::En, NetError::UnsupportedScheme(scheme)) => {
                format!("Unsupported URL scheme: {}", sanitize_inline(scheme))
            }
            (Language::Pl, NetError::UnsupportedScheme(scheme)) => {
                format!("Nieobsługiwany schemat URL: {}", sanitize_inline(scheme))
            }
            (Language::En, NetError::Http(msg)) => {
                format!("Network error: {}", sanitize_inline(msg))
            }
            (Language::Pl, NetError::Http(msg)) => {
                format!("Błąd sieci: {}", sanitize_inline(msg))
            }
            (Language::En, NetError::HttpStatus { status, url }) => format!(
                "Server returned HTTP {status} for {}",
                sanitize_inline(url.as_str())
            ),
            (Language::Pl, NetError::HttpStatus { status, url }) => format!(
                "Serwer zwrócił kod HTTP {status} dla {}",
                sanitize_inline(url.as_str())
            ),
            (Language::En, NetError::TooManyRedirects) => {
                format!("Too many redirects (limit {MAX_REDIRECTS})")
            }
            (Language::Pl, NetError::TooManyRedirects) => {
                format!("Przekroczono limit przekierowań ({MAX_REDIRECTS})")
            }
            (Language::En, NetError::CrossOriginPostRedirect { from, to }) => format!(
                "Refused cross-origin POST redirect (307/308): {} -> {}",
                sanitize_inline(from),
                sanitize_inline(to)
            ),
            (Language::Pl, NetError::CrossOriginPostRedirect { from, to }) => format!(
                "Odmówiono przekierowania POST (307/308) z treścią na inny origin: {} -> {}",
                sanitize_inline(from),
                sanitize_inline(to)
            ),
            (Language::En, NetError::InsecurePasswordRedirect(to)) => format!(
                "Refused to send password form over unencrypted HTTP ({})",
                sanitize_inline(to)
            ),
            (Language::Pl, NetError::InsecurePasswordRedirect(to)) => format!(
                "Odmówiono wysłania formularza z hasłem przez nieszyfrowane HTTP ({})",
                sanitize_inline(to)
            ),
            (Language::En, NetError::DuckDuckGoChallenge) => {
                "DuckDuckGo requires verification (HTTP 202) — try again later or enter a URL"
                    .to_owned()
            }
            (Language::Pl, NetError::DuckDuckGoChallenge) => {
                "DuckDuckGo wymaga weryfikacji (HTTP 202) — spróbuj później lub wpisz adres strony"
                    .to_owned()
            }
            (Language::En, NetError::InvalidSearchTemplate(msg)) => format!(
                "Invalid search template: {}",
                sanitize_inline(msg)
            ),
            (Language::Pl, NetError::InvalidSearchTemplate(msg)) => format!(
                "Nieprawidłowy szablon wyszukiwarki: {}",
                sanitize_inline(msg)
            ),
            (Language::En, NetError::UnsupportedContentType(ct)) => {
                format!("Unsupported content type: {}", sanitize_inline(ct))
            }
            (Language::Pl, NetError::UnsupportedContentType(ct)) => {
                format!("Nieobsługiwany typ treści: {}", sanitize_inline(ct))
            }
            (Language::En, NetError::DownloadRequired(offer)) => {
                format!("File to download: {}", sanitize_inline(&offer.filename))
            }
            (Language::Pl, NetError::DownloadRequired(offer)) => {
                format!("Plik do pobrania: {}", sanitize_inline(&offer.filename))
            }
            (Language::En, NetError::DownloadCancelled) => "Download cancelled".to_owned(),
            (Language::Pl, NetError::DownloadCancelled) => "Anulowano pobieranie".to_owned(),
            (Language::En, NetError::DownloadTooLarge { limit_bytes }) => format!(
                "File exceeds download size limit ({})",
                format_byte_size(*limit_bytes)
            ),
            (Language::Pl, NetError::DownloadTooLarge { limit_bytes }) => format!(
                "Plik przekracza limit rozmiaru pobierania ({})",
                format_byte_size(*limit_bytes)
            ),
            (Language::En, NetError::NoDownloadDir) => {
                "Cannot determine download directory (XDG_DOWNLOAD_DIR and HOME are unset)"
                    .to_owned()
            }
            (Language::Pl, NetError::NoDownloadDir) => {
                "Nie można ustalić katalogu pobierania (brak XDG_DOWNLOAD_DIR i HOME)".to_owned()
            }
            (Language::En, NetError::ResponseTooLarge { limit_bytes }) => format!(
                "Response exceeds size limit ({} MiB)",
                limit_bytes / (1024 * 1024)
            ),
            (Language::Pl, NetError::ResponseTooLarge { limit_bytes }) => format!(
                "Odpowiedź przekracza limit rozmiaru ({} MiB)",
                limit_bytes / (1024 * 1024)
            ),
            (Language::En, NetError::NoDataDir) => {
                "Cannot determine data directory for cookies (XDG_DATA_HOME and HOME are unset)"
                    .to_owned()
            }
            (Language::Pl, NetError::NoDataDir) => {
                "Nie można ustalić katalogu danych dla cookies (brak XDG_DATA_HOME i HOME)"
                    .to_owned()
            }
            (Language::En, NetError::CorruptedCookies { path, detail }) => format!(
                "Corrupted cookies file ({}): {}",
                sanitize_inline(&path.display().to_string()),
                sanitize_inline(detail)
            ),
            (Language::Pl, NetError::CorruptedCookies { path, detail }) => format!(
                "Uszkodzony plik cookies ({}): {}",
                sanitize_inline(&path.display().to_string()),
                sanitize_inline(detail)
            ),
            (Language::En, NetError::Io(err)) => {
                format!("I/O error: {}", sanitize_inline(&err.to_string()))
            }
            (Language::Pl, NetError::Io(err)) => {
                format!(
                    "Błąd operacji wejścia/wyjścia: {}",
                    sanitize_inline(&err.to_string())
                )
            }
        }
    }
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.localized(Language::En))
    }
}

impl std::error::Error for NetError {}

/// Returns the default download directory:
/// `$XDG_DOWNLOAD_DIR` or `~/Downloads`.
pub fn default_download_dir() -> Result<PathBuf, NetError> {
    if let Some(xdg) = env::var_os("XDG_DOWNLOAD_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join("Downloads"));
    }
    Err(NetError::NoDownloadDir)
}

/// Formats a byte count in human-readable IEC units.
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    }
}

/// Sanitizes an untrusted server-supplied filename into a safe single path component.
///
/// Strips control characters, path separators (`/` and `\`), and leading/trailing dots.
/// Falls back to `"download"` if nothing safe remains.
#[cfg(test)]
pub fn sanitize_download_filename(raw: &str) -> String {
    sanitize_download_filename_opt(raw).unwrap_or_else(|| "download".to_string())
}

fn sanitize_download_filename_opt(raw: &str) -> Option<String> {
    let cleaned: String = sanitize_inline(raw)
        .chars()
        .filter(|c| !c.is_control())
        .collect();

    let last_component = cleaned
        .split(['/', '\\'])
        .rfind(|seg| !seg.trim().is_empty())
        .unwrap_or("");

    let trimmed = last_component
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());

    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }

    // Cap length below typical 255-byte filesystem NAME_MAX while preserving valid UTF-8.
    const MAX_NAME_BYTES: usize = 200;
    let mut bounded = String::new();
    for ch in trimmed.chars() {
        if bounded.len() + ch.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        bounded.push(ch);
    }
    let final_name = bounded.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if final_name.is_empty() {
        None
    } else {
        Some(final_name.to_string())
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a `Content-Disposition` header, returning `(is_attachment, raw_filename)`.
fn parse_content_disposition(header: &str) -> (bool, Option<String>) {
    let mut parts = header.split(';');
    let disp_type = parts
        .next()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let is_attachment = disp_type == "attachment";

    let mut filename_star: Option<String> = None;
    let mut filename_plain: Option<String> = None;

    for param in parts {
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();

        if key.eq_ignore_ascii_case("filename*") {
            let unquoted = val.trim_matches('"');
            if let Some((_, rest)) = unquoted.split_once('\'')
                && let Some((_, encoded)) = rest.split_once('\'')
            {
                let decoded = percent_decode_utf8(encoded);
                if !decoded.is_empty() {
                    filename_star = Some(decoded);
                }
            }
        } else if key.eq_ignore_ascii_case("filename") && filename_plain.is_none() {
            let unquoted = val.trim_matches('"').replace("\\\"", "\"");
            if !unquoted.is_empty() {
                filename_plain = Some(unquoted);
            }
        }
    }

    (is_attachment, filename_star.or(filename_plain))
}

/// Derives a safe download filename from `Content-Disposition` or the URL path.
pub fn derive_download_filename(content_disposition: Option<&str>, url: &Url) -> String {
    if let Some(cd) = content_disposition {
        let (_, raw_name) = parse_content_disposition(cd);
        if let Some(name) = raw_name.as_deref().and_then(sanitize_download_filename_opt) {
            return name;
        }
    }

    if let Some(segments) = url.path_segments()
        && let Some(last) = segments.rev().find(|s| !s.is_empty())
    {
        let decoded = percent_decode_utf8(last);
        if let Some(name) = sanitize_download_filename_opt(&decoded) {
            return name;
        }
    }

    "download".to_string()
}

/// Creates a brand-new file in `dir` without ever overwriting an existing file.
/// Uses `O_CREAT | O_EXCL` (`create_new`) and non-executable mode `0644` on Unix.
fn create_unique_download_file(dir: &Path, filename: &str) -> io::Result<(PathBuf, fs::File)> {
    fs::create_dir_all(dir)?;

    let (stem, ext) = match filename.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < filename.len() => (&filename[..dot], Some(&filename[dot + 1..])),
        _ => (filename, None),
    };

    for attempt in 0u32..=10_000 {
        let candidate_name = if attempt == 0 {
            filename.to_string()
        } else if let Some(ext) = ext {
            format!("{stem}-{attempt}.{ext}")
        } else {
            format!("{stem}-{attempt}")
        };
        let candidate = dir.join(candidate_name);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o644);
        }

        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "zbyt wiele plików o tej samej nazwie w katalogu pobierania",
    ))
}

/// Returns the default persistent cookie file path:
/// `$XDG_DATA_HOME/termweb/cookies` or `~/.local/share/termweb/cookies`.
pub fn default_cookies_path() -> Result<PathBuf, NetError> {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("termweb").join("cookies"));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("termweb")
            .join("cookies"));
    }
    Err(NetError::NoDataDir)
}

/// Thread-safe RFC 6265 cookie jar with Mozilla Public Suffix List enforcement.
///
/// - `Secure` cookies are sent only over `https://`.
/// - Public suffixes (e.g. `com`, `co.uk`, `com.pl`) cannot be set as domain cookies.
/// - Session cookies stay in memory only; persistent unexpired cookies can be saved atomically
///   with mode `0600` via [`CookieJar::save`].
pub struct CookieJar {
    store: Mutex<CookieStore>,
}

impl CookieJar {
    pub fn new() -> Self {
        Self {
            store: Mutex::new(CookieStore::default()),
        }
    }

    /// Loads persistent cookies from `path`.
    ///
    /// A missing file yields an empty jar. A corrupted file returns [`NetError::CorruptedCookies`]
    /// without modifying or wiping the file.
    pub fn load(path: &Path) -> Result<Self, NetError> {
        let file = match fs::File::open(path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(err) => return Err(NetError::Io(err)),
        };

        let store = cookie_store::serde::json::load(BufReader::new(file)).map_err(|err| {
            NetError::CorruptedCookies {
                path: path.to_path_buf(),
                detail: err.to_string(),
            }
        })?;

        Ok(Self {
            store: Mutex::new(store),
        })
    }

    /// Atomically saves only unexpired persistent cookies to `path` with mode `0600` on Unix.
    /// Session cookies remain in memory only and are not persisted.
    pub fn save(&self, path: &Path) -> Result<(), NetError> {
        let parent = path.parent().ok_or_else(|| {
            NetError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ścieżka cookies nie ma katalogu nadrzędnego",
            ))
        })?;
        fs::create_dir_all(parent).map_err(NetError::Io)?;

        let mut encoded = Vec::new();
        {
            let store = self
                .store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cookie_store::serde::json::save(&store, &mut encoded)
                .map_err(|err| NetError::Io(io::Error::other(err.to_string())))?;
        }

        let seq = COOKIE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".cookies.tmp.{}.{seq}", std::process::id()));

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
            return Err(NetError::Io(err));
        }

        Ok(())
    }

    fn insert_header_value(&self, header: &str, url: &Url) {
        let Ok(mut raw) = RawCookie::parse(header.to_owned()) else {
            return;
        };

        // Enforce RFC 6265 §5.3 public suffix rejection using the compiled Mozilla PSL.
        if let Some(domain_attr) = raw.domain().map(str::to_owned) {
            let normalized = domain_attr.trim_start_matches('.').to_ascii_lowercase();
            if is_public_suffix(&normalized) {
                let req_host = url.host_str().map(str::to_ascii_lowercase);
                if req_host.as_deref() == Some(normalized.as_str()) {
                    // RFC 6265 §5.3 step 5: identical to request host -> treat as host-only.
                    raw.unset_domain();
                } else {
                    return;
                }
            }
        }

        let mut store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = store.insert_raw(&raw, url);
    }

    fn cookie_header_for(&self, url: &Url) -> Option<String> {
        let store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pairs: Vec<String> = store
            .get_request_values(url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        (!pairs.is_empty()).then(|| pairs.join("; "))
    }
}

impl Default for CookieJar {
    fn default() -> Self {
        Self::new()
    }
}

impl reqwest::cookie::CookieStore for CookieJar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        for val in cookie_headers {
            if let Ok(s) = val.to_str() {
                self.insert_header_value(s, url);
            }
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let header = self.cookie_header_for(url)?;
        HeaderValue::from_str(&header).ok()
    }
}

/// Returns true if `domain` is a Mozilla Public Suffix (e.g. `com`, `co.uk`, `com.pl`, `github.io`)
/// with no registrable label before it.
fn is_public_suffix(domain: &str) -> bool {
    if domain.is_empty() {
        return true;
    }
    // IP addresses are not domain names on the PSL.
    if domain.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    // `psl::domain` returns `None` when the whole input is a public suffix (or a TLD).
    psl::domain(domain.as_bytes()).is_none()
}

#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub final_url: Url,
    pub content_type: String,
    pub body: String,
}

pub struct HttpClient {
    client: Client,
    download_client: Client,
    cookies: Arc<CookieJar>,
}

impl HttpClient {
    #[cfg(test)]
    pub fn new() -> Result<Self, NetError> {
        Self::with_cookies(Arc::new(CookieJar::new()))
    }

    pub fn with_cookies(cookies: Arc<CookieJar>) -> Result<Self, NetError> {
        // Redirects are handled manually in `send_with_redirects` so we can enforce
        // POST 301/302/303 -> GET, block cross-origin 307/308 POST body redirects,
        // and block HTTPS -> HTTP password redirects.
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(Policy::none())
            .cookie_provider(Arc::clone(&cookies))
            .user_agent("termweb/0.1")
            .build()
            .map_err(|e| NetError::Http(e.to_string()))?;

        // Streaming downloads should not be aborted by the short total page timeout;
        // enforce connect timeout only, while user can cancel at any time.
        let download_client = Client::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            .redirect(Policy::none())
            .cookie_provider(Arc::clone(&cookies))
            .user_agent("termweb/0.1")
            .build()
            .map_err(|e| NetError::Http(e.to_string()))?;

        Ok(Self {
            client,
            download_client,
            cookies,
        })
    }

    pub fn cookies(&self) -> Arc<CookieJar> {
        Arc::clone(&self.cookies)
    }

    pub fn fetch(&self, url: &Url) -> Result<FetchResponse, NetError> {
        self.send_with_redirects(FormMethod::Get, url, None, false)
    }

    /// Fetches raw bytes over HTTP(S) using the shared client (cookies, timeout, redirect limit),
    /// rejecting responses larger than `max_bytes`.
    pub fn fetch_bytes(&self, url: &Url, max_bytes: usize) -> Result<Vec<u8>, NetError> {
        let response = self.open_get_stream(&self.client, url, None)?;
        let declared_len = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| response.content_length());
        if let Some(len) = declared_len
            && len > max_bytes as u64
        {
            return Err(NetError::ResponseTooLarge {
                limit_bytes: max_bytes,
            });
        }

        let mut buf = Vec::new();
        let mut limited = response.take((max_bytes as u64).saturating_add(1));
        limited.read_to_end(&mut buf).map_err(NetError::Io)?;
        if buf.len() > max_bytes {
            return Err(NetError::ResponseTooLarge {
                limit_bytes: max_bytes,
            });
        }
        Ok(buf)
    }

    /// Probes a URL with GET (without reading the body) to determine filename and size
    /// before prompting the user for download confirmation.
    pub fn probe_download(&self, url: &Url) -> Result<DownloadOffer, NetError> {
        let response = self.open_get_stream(&self.client, url, None)?;
        let final_url = response.url().clone();
        let cd_header = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok());
        let content_type_header = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let (media_type, _) = parse_content_type(content_type_header);
        let content_length = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| response.content_length());
        let filename = derive_download_filename(cd_header, &final_url);
        drop(response);

        Ok(DownloadOffer {
            url: final_url,
            filename,
            content_length,
            content_type: media_type,
        })
    }

    /// Streams `url` into a unique non-executable file inside `dir`, enforcing `max_bytes`
    /// and cooperative `cancel`. Any incomplete file is deleted on error or cancellation.
    pub fn download_to_dir<F>(
        &self,
        url: &Url,
        suggested_filename: &str,
        dir: &Path,
        max_bytes: u64,
        cancel: &AtomicBool,
        mut on_progress: F,
    ) -> Result<(PathBuf, u64), NetError>
    where
        F: FnMut(u64, Option<u64>),
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(NetError::DownloadCancelled);
        }

        let mut response = self.open_get_stream(&self.download_client, url, Some(cancel))?;
        let final_url = response.url().clone();
        let total = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| response.content_length());

        if let Some(len) = total
            && len > max_bytes
        {
            return Err(NetError::DownloadTooLarge {
                limit_bytes: max_bytes,
            });
        }

        if cancel.load(Ordering::Relaxed) {
            return Err(NetError::DownloadCancelled);
        }

        let cd_header = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok());
        let safe_name = sanitize_download_filename_opt(suggested_filename)
            .unwrap_or_else(|| derive_download_filename(cd_header, &final_url));
        let (dest_path, mut file) = create_unique_download_file(dir, &safe_name).map_err(NetError::Io)?;

        let mut buf = [0u8; DOWNLOAD_CHUNK_BYTES];
        let mut written: u64 = 0;
        let mut last_report = Instant::now();

        let stream_res: Result<(), NetError> = (|| {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(NetError::DownloadCancelled);
                }
                let n = response.read(&mut buf).map_err(NetError::Io)?;
                if n == 0 {
                    break;
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err(NetError::DownloadCancelled);
                }
                written = written.saturating_add(n as u64);
                if written > max_bytes {
                    return Err(NetError::DownloadTooLarge {
                        limit_bytes: max_bytes,
                    });
                }
                file.write_all(&buf[..n]).map_err(NetError::Io)?;
                if last_report.elapsed() >= Duration::from_millis(100) {
                    on_progress(written, total);
                    last_report = Instant::now();
                }
            }
            file.flush().map_err(NetError::Io)?;
            Ok(())
        })();

        drop(file);

        if let Err(err) = stream_res {
            let _ = fs::remove_file(&dest_path);
            return Err(err);
        }

        on_progress(written, total);
        Ok((dest_path, written))
    }

    fn open_get_stream(
        &self,
        client: &Client,
        initial_url: &Url,
        cancel: Option<&AtomicBool>,
    ) -> Result<reqwest::blocking::Response, NetError> {
        validate_scheme(initial_url)?;
        let mut current_url = initial_url.clone();

        for hop in 0..=MAX_REDIRECTS {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(NetError::DownloadCancelled);
            }
            let response = client
                .get(current_url.clone())
                .send()
                .map_err(|e| NetError::Http(e.to_string()))?;
            let status = response.status().as_u16();

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop >= MAX_REDIRECTS {
                    return Err(NetError::TooManyRedirects);
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        NetError::Http(format!("Przekierowanie HTTP {status} bez nagłówka Location"))
                    })?;
                let next_url = current_url
                    .join(location.trim())
                    .map_err(|e| NetError::InvalidUrl(e.to_string()))?;
                validate_scheme(&next_url)?;
                current_url = next_url;
                continue;
            }

            let final_url = response.url().clone();
            validate_scheme(&final_url)?;
            check_response_status(status, &final_url)?;
            return Ok(response);
        }

        Err(NetError::TooManyRedirects)
    }

    pub fn submit(&self, request: &FormRequest) -> Result<FetchResponse, NetError> {
        if request.has_password
            && (request.url.scheme() != "https" || request.source_url.scheme() != "https")
        {
            return Err(NetError::InsecurePasswordRedirect(
                request.url.as_str().to_string(),
            ));
        }
        self.send_with_redirects(
            request.method,
            &request.url,
            request.body.as_deref(),
            request.has_password,
        )
    }

    fn send_with_redirects(
        &self,
        initial_method: FormMethod,
        initial_url: &Url,
        initial_body: Option<&str>,
        has_password: bool,
    ) -> Result<FetchResponse, NetError> {
        validate_scheme(initial_url)?;
        if has_password && initial_url.scheme() != "https" {
            return Err(NetError::InsecurePasswordRedirect(
                initial_url.as_str().to_string(),
            ));
        }

        let mut method = initial_method;
        let mut current_url = initial_url.clone();
        let mut body: Option<String> = initial_body.map(str::to_owned);

        for hop in 0..=MAX_REDIRECTS {
            let mut req = match method {
                FormMethod::Get => self.client.get(current_url.clone()),
                FormMethod::Post => self.client.post(current_url.clone()),
            }
            .header(
                ACCEPT,
                "text/html, application/xhtml+xml, text/plain;q=0.9, */*;q=0.1",
            );

            if let Some(ref payload) = body {
                req = req
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(payload.clone());
            }

            let response = req.send().map_err(|e| NetError::Http(e.to_string()))?;
            let status = response.status().as_u16();

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop >= MAX_REDIRECTS {
                    return Err(NetError::TooManyRedirects);
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        NetError::Http(format!("Przekierowanie HTTP {status} bez nagłówka Location"))
                    })?;
                let next_url = current_url
                    .join(location.trim())
                    .map_err(|e| NetError::InvalidUrl(e.to_string()))?;
                validate_scheme(&next_url)?;

                if has_password && next_url.scheme() != "https" {
                    return Err(NetError::InsecurePasswordRedirect(
                        next_url.as_str().to_string(),
                    ));
                }

                match status {
                    301..=303 if method == FormMethod::Post => {
                        method = FormMethod::Get;
                        body = None;
                    }
                    307 | 308
                        if body.is_some() && current_url.origin() != next_url.origin() =>
                    {
                        return Err(NetError::CrossOriginPostRedirect {
                            from: current_url.as_str().to_string(),
                            to: next_url.as_str().to_string(),
                        });
                    }
                    _ => {}
                }

                current_url = next_url;
                continue;
            }

            let final_url = response.url().clone();
            validate_scheme(&final_url)?;
            check_response_status(status, &final_url)?;

            let content_type_header = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let content_disposition_header = response
                .headers()
                .get(CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok());

            let (media_type, header_charset) = parse_content_type(content_type_header);
            let is_attachment = content_disposition_header
                .is_some_and(|cd| parse_content_disposition(cd).0);

            if is_attachment || !is_allowed_media_type(&media_type) {
                if method == FormMethod::Get {
                    let content_length = response
                        .headers()
                        .get(CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .or_else(|| response.content_length());
                    let filename = derive_download_filename(content_disposition_header, &final_url);
                    return Err(NetError::DownloadRequired(Box::new(DownloadOffer {
                        url: final_url,
                        filename,
                        content_length,
                        content_type: media_type,
                    })));
                }
                return Err(NetError::UnsupportedContentType(if media_type.is_empty() {
                    "brak nagłówka Content-Type".to_string()
                } else {
                    media_type
                }));
            }

            // Limit size AFTER decompression by reading from Response via Read::take.
            let mut buf = Vec::new();
            response
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .map_err(NetError::Io)?;

            if buf.len() > MAX_BODY_BYTES {
                return Err(NetError::ResponseTooLarge {
                    limit_bytes: MAX_BODY_BYTES,
                });
            }

            let decoded = decode_body(&buf, &media_type, header_charset.as_deref());

            return Ok(FetchResponse {
                final_url,
                content_type: media_type,
                body: decoded,
            });
        }

        Err(NetError::TooManyRedirects)
    }
}

/// Decodes raw response bytes using BOM -> HTTP Content-Type charset -> HTML `<meta charset>` -> UTF-8.
fn decode_body(buf: &[u8], media_type: &str, header_charset: Option<&str>) -> String {
    if let Some((bom_encoding, bom_len)) = Encoding::for_bom(buf) {
        let (decoded, _) = bom_encoding.decode_without_bom_handling(&buf[bom_len..]);
        return decoded.into_owned();
    }

    let encoding = header_charset
        .and_then(|label| Encoding::for_label(label.as_bytes()))
        .or_else(|| {
            if matches!(media_type, "text/html" | "application/xhtml+xml") {
                sniff_meta_charset(buf).and_then(|label| Encoding::for_label(label.as_bytes()))
            } else {
                None
            }
        })
        .unwrap_or(encoding_rs::UTF_8);

    let (decoded, _, _) = encoding.decode(buf);
    decoded.into_owned()
}

/// Prescans the first 1024 bytes of an HTML document for `<meta charset="...">` or
/// `<meta http-equiv="Content-Type" content="...; charset=...">`.
fn sniff_meta_charset(buf: &[u8]) -> Option<String> {
    let limit = buf.len().min(META_CHARSET_PRESCAN_BYTES);
    let head = String::from_utf8_lossy(&buf[..limit]);
    let lower = head.to_ascii_lowercase();

    let mut pos = 0;
    while let Some(rel) = lower[pos..].find('<') {
        let start = pos + rel;
        if lower[start..].starts_with("<!--") {
            match lower[start + 4..].find("-->") {
                Some(end) => {
                    pos = start + 4 + end + 3;
                    continue;
                }
                None => break,
            }
        }

        let Some(tag_end_rel) = lower[start..].find('>') else {
            break;
        };
        let tag_end = start + tag_end_rel;
        let tag_lower = &lower[start + 1..tag_end];

        if tag_lower.starts_with("meta")
            && tag_lower
                .as_bytes()
                .get(4)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/')
        {
            let attrs = &head[start + 5..tag_end];
            if let Some(cs) = extract_meta_tag_charset(attrs) {
                return Some(cs);
            }
        }

        pos = tag_end + 1;
    }

    None
}

fn extract_meta_tag_charset(attrs: &str) -> Option<String> {
    let pairs = parse_simple_html_attrs(attrs);

    // Form 1: <meta charset="windows-1250">
    if let Some((_, val)) = pairs.iter().find(|(k, _)| k.eq_ignore_ascii_case("charset")) {
        let cleaned = val.trim();
        if !cleaned.is_empty() {
            return Some(cleaned.to_string());
        }
    }

    // Form 2: <meta http-equiv="Content-Type" content="text/html; charset=ISO-8859-2">
    let is_content_type = pairs.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("http-equiv") && v.trim().eq_ignore_ascii_case("content-type")
    });
    if is_content_type
        && let Some((_, content)) = pairs.iter().find(|(k, _)| k.eq_ignore_ascii_case("content"))
    {
        let (_, charset) = parse_content_type(content);
        if charset.is_some() {
            return charset;
        }
    }

    None
}

fn parse_simple_html_attrs(input: &str) -> Vec<(String, String)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let key_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let key = &input[key_start..i];

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let val = if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let slice = &input[val_start..i];
                if i < len {
                    i += 1;
                }
                slice
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
                    i += 1;
                }
                &input[val_start..i]
            };

            if !key.is_empty() {
                out.push((key.to_string(), val.to_string()));
            }
        }
    }

    out
}

/// Parses user-entered address into an HTTP/HTTPS [`Url`].
///
/// Missing scheme defaults to `https://`. Any scheme other than `http` or `https` is rejected.
pub fn parse_user_url(input: &str) -> Result<Url, NetError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(NetError::InvalidUrl("pusty adres".to_string()));
    }

    let candidate = if has_scheme_separator(trimmed) {
        trimmed.to_string()
    } else if let Some(scheme) = explicit_non_host_scheme(trimmed) {
        return Err(NetError::UnsupportedScheme(scheme.to_string()));
    } else {
        format!("https://{trimmed}")
    };

    let url = Url::parse(&candidate).map_err(|e| NetError::InvalidUrl(e.to_string()))?;
    validate_scheme(&url)?;

    if url.host().is_none() {
        return Err(NetError::InvalidUrl("brak nazwy hosta".to_string()));
    }

    Ok(url)
}

/// Parses address-bar input: treats URLs as addresses and plain queries as searches.
///
/// Uses `TERMWEB_SEARCH` (template containing `{}`) when set, otherwise `default_template`
/// (from saved settings), otherwise DuckDuckGo Lite.
pub fn parse_address_or_search_with_default(
    input: &str,
    default_template: Option<&str>,
) -> Result<Url, NetError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(NetError::InvalidUrl("empty address".to_string()));
    }

    if has_scheme_separator(trimmed)
        || explicit_non_host_scheme(trimmed).is_some()
        || looks_like_address(trimmed)
    {
        return parse_user_url(trimmed);
    }

    match env::var(SEARCH_ENV_VAR) {
        Ok(template) => build_search_url(trimmed, Some(&template)),
        Err(env::VarError::NotPresent) => build_search_url(trimmed, default_template),
        Err(env::VarError::NotUnicode(_)) => Err(NetError::InvalidSearchTemplate(
            "value is not valid UTF-8".to_string(),
        )),
    }
}

/// Validates a search URL template (must contain `{}`, be a valid `http`/`https` URL with host).
pub fn validate_search_template(template: &str) -> Result<(), NetError> {
    build_search_url("test", Some(template)).map(|_| ())
}

/// Pure version of [`parse_address_or_search`] that accepts an explicit search template
/// instead of reading `TERMWEB_SEARCH` from the environment.
#[cfg(test)]
fn parse_address_or_search_with_template(
    input: &str,
    search_template: Option<&str>,
) -> Result<Url, NetError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(NetError::InvalidUrl("pusty adres".to_string()));
    }

    if has_scheme_separator(trimmed)
        || explicit_non_host_scheme(trimmed).is_some()
        || looks_like_address(trimmed)
    {
        return parse_user_url(trimmed);
    }

    build_search_url(trimmed, search_template)
}

/// Builds a search URL from a query and an optional template containing `{}`.
///
/// When `template` is `None`, defaults to DuckDuckGo Lite. Invalid templates (missing `{}`,
/// invalid URL, or non-http/https scheme) return an error without falling back.
pub fn build_search_url(query: &str, template: Option<&str>) -> Result<Url, NetError> {
    let raw_template = template.unwrap_or(DEFAULT_SEARCH_TEMPLATE).trim();
    if !raw_template.contains("{}") {
        return Err(NetError::InvalidSearchTemplate(
            "szablon musi zawierać znacznik {}".to_string(),
        ));
    }

    let encoded: String = form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let candidate = raw_template.replace("{}", &encoded);

    let url = Url::parse(&candidate)
        .map_err(|e| NetError::InvalidSearchTemplate(format!("niepoprawny adres URL ({e})")))?;

    if !is_http_scheme(&url) {
        return Err(NetError::InvalidSearchTemplate(format!(
            "dozwolone są wyłącznie schematy http i https (podano: {})",
            url.scheme()
        )));
    }

    if url.host().is_none() {
        return Err(NetError::InvalidSearchTemplate(
            "brak nazwy hosta w szablonie".to_string(),
        ));
    }

    Ok(url)
}

/// Resolves an HTML `href` or `src` against `base`, allowing only `http`/`https` URLs.
///
/// Also unwraps DuckDuckGo Lite redirect links (`//duckduckgo.com/l/?uddg=...`) to their target
/// URL, rejecting non-HTTP(S) targets.
pub fn resolve_http_url(base: &Url, raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let resolved = base.join(trimmed).ok()?;
    if !is_http_scheme(&resolved) {
        return None;
    }

    unwrap_ddg_redirect(resolved)
}

fn check_response_status(status: u16, final_url: &Url) -> Result<(), NetError> {
    if status == 202 && is_duckduckgo_host(final_url) {
        return Err(NetError::DuckDuckGoChallenge);
    }
    if !(200..300).contains(&status) {
        return Err(NetError::HttpStatus {
            status,
            url: final_url.clone(),
        });
    }
    Ok(())
}

fn is_duckduckgo_host(url: &Url) -> bool {
    url.host_str().is_some_and(|h| {
        let lower = h.to_ascii_lowercase();
        lower == "duckduckgo.com" || lower.ends_with(".duckduckgo.com")
    })
}

fn unwrap_ddg_redirect(url: Url) -> Option<Url> {
    if is_duckduckgo_host(&url)
        && matches!(url.path(), "/l/" | "/l")
        && let Some((_, target)) = url.query_pairs().find(|(k, _)| k == "uddg")
    {
        let parsed = Url::parse(&target).ok()?;
        return is_http_scheme(&parsed).then_some(parsed);
    }

    Some(url)
}

fn is_http_scheme(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

fn validate_scheme(url: &Url) -> Result<(), NetError> {
    if is_http_scheme(url) {
        Ok(())
    } else {
        Err(NetError::UnsupportedScheme(url.scheme().to_string()))
    }
}

/// Returns true only when `://` appears as the scheme separator at the start of the URL
/// (before any `/`, `?`, or `#`), preventing false positives like `example.com/?u=http://x`.
fn has_scheme_separator(input: &str) -> bool {
    let prefix_end = input.find(['/', '?', '#']).unwrap_or(input.len());
    let Some(colon_pos) = input[..prefix_end].find(':') else {
        return false;
    };
    input[colon_pos..].starts_with("://")
}

/// Detects schemes without `://` (such as `javascript:`, `file:`, `mailto:`, `data:`)
/// while allowing `host:port` (such as `localhost:8080/path`).
fn explicit_non_host_scheme(input: &str) -> Option<&str> {
    let prefix_end = input.find(['/', '?', '#']).unwrap_or(input.len());
    let head = &input[..prefix_end];
    let (before_colon, after_colon) = head.split_once(':')?;

    if !after_colon.is_empty() && after_colon.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }

    let mut chars = before_colon.chars();
    let first = chars.next()?;
    if first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        Some(before_colon)
    } else {
        None
    }
}

fn looks_like_address(input: &str) -> bool {
    if input.chars().any(char::is_whitespace) {
        return false;
    }

    let prefix_end = input.find(['/', '?', '#']).unwrap_or(input.len());
    let authority = &input[..prefix_end];
    if authority.is_empty() {
        return false;
    }

    // Bracketed IPv6 literal, with optional `:port` (e.g. `[::1]` or `[::1]:8080`).
    if let Some(rest) = authority.strip_prefix('[')
        && let Some((addr, tail)) = rest.split_once(']')
        && addr.parse::<std::net::Ipv6Addr>().is_ok()
    {
        return tail.is_empty()
            || tail
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    }

    if authority.contains('.') || authority.eq_ignore_ascii_case("localhost") {
        return true;
    }

    if let Some((host, port)) = authority.split_once(':')
        && !host.is_empty()
        && !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }

    false
}

fn parse_content_type(header: &str) -> (String, Option<String>) {
    let mut parts = header.split(';');
    let media_type = parts
        .next()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let mut charset = None;
    for param in parts {
        if let Some((key, val)) = param.split_once('=')
            && key.trim().eq_ignore_ascii_case("charset")
        {
            let cleaned = val.trim().trim_matches('"').trim_matches('\'');
            if !cleaned.is_empty() {
                charset = Some(cleaned.to_string());
                break;
            }
        }
    }

    (media_type, charset)
}

fn is_allowed_media_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "text/html" | "application/xhtml+xml" | "text/plain"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn defaults_missing_scheme_to_https() {
        let url = parse_user_url("example.com").unwrap();
        assert_eq!(url.as_str(), "https://example.com/");
    }

    #[test]
    fn handles_scheme_separator_inside_query_string() {
        let url = parse_user_url("example.com/?u=http://x").unwrap();
        assert_eq!(url.as_str(), "https://example.com/?u=http://x");
    }

    #[test]
    fn preserves_http_and_https() {
        let http = parse_user_url("http://example.com/a?b=1").unwrap();
        assert_eq!(http.scheme(), "http");
        assert_eq!(http.as_str(), "http://example.com/a?b=1");

        let https = parse_user_url("  https://example.com/test  ").unwrap();
        assert_eq!(https.scheme(), "https");
        assert_eq!(https.as_str(), "https://example.com/test");
    }

    #[test]
    fn supports_host_with_port_and_ipv6_without_scheme() {
        let url = parse_user_url("localhost:8080/status").unwrap();
        assert_eq!(url.as_str(), "https://localhost:8080/status");

        let v6 = parse_address_or_search_with_template("[::1]:8080/test", None).unwrap();
        assert_eq!(v6.as_str(), "https://[::1]:8080/test");

        let v6_bare = parse_address_or_search_with_template("[::1]", None).unwrap();
        assert_eq!(v6_bare.as_str(), "https://[::1]/");
    }

    #[test]
    fn rejects_disallowed_schemes() {
        for bad in [
            "ftp://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "mailto:user@example.com",
            "about:blank",
        ] {
            let err = parse_user_url(bad).unwrap_err();
            assert!(
                matches!(err, NetError::UnsupportedScheme(_)),
                "expected UnsupportedScheme for {bad}, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_empty_or_invalid_urls() {
        assert!(matches!(parse_user_url(""), Err(NetError::InvalidUrl(_))));
        assert!(matches!(parse_user_url("   "), Err(NetError::InvalidUrl(_))));
        assert!(matches!(
            parse_user_url("https://"),
            Err(NetError::InvalidUrl(_))
        ));
    }

    #[test]
    fn sends_search_queries_to_duckduckgo_lite() {
        let q1 = parse_address_or_search_with_template("rust programming", None).unwrap();
        assert_eq!(
            q1.as_str(),
            "https://lite.duckduckgo.com/lite/?q=rust+programming"
        );

        let q2 = parse_address_or_search_with_template("termweb", None).unwrap();
        assert_eq!(q2.as_str(), "https://lite.duckduckgo.com/lite/?q=termweb");
    }

    #[test]
    fn builds_custom_search_url_and_url_encodes_query() {
        let url = parse_address_or_search_with_template(
            "rust & c++ zażółć",
            Some("https://marginalia-search.com/search?query={}"),
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://marginalia-search.com/search?query=rust+%26+c%2B%2B+za%C5%BC%C3%B3%C5%82%C4%87"
        );
    }

    #[test]
    fn rejects_invalid_search_templates_without_fallback() {
        let missing_placeholder =
            build_search_url("rust", Some("https://marginalia-search.com/search?query="))
                .unwrap_err();
        assert!(matches!(
            missing_placeholder,
            NetError::InvalidSearchTemplate(_)
        ));
        assert!(missing_placeholder.to_string().contains("{}"));

        let bad_scheme = build_search_url("rust", Some("javascript:alert('{}')")).unwrap_err();
        assert!(matches!(bad_scheme, NetError::InvalidSearchTemplate(_)));
        assert!(bad_scheme.to_string().contains("http"));

        let file_scheme = build_search_url("rust", Some("file:///tmp/{}")).unwrap_err();
        assert!(matches!(file_scheme, NetError::InvalidSearchTemplate(_)));

        let empty = build_search_url("rust", Some("   ")).unwrap_err();
        assert!(matches!(empty, NetError::InvalidSearchTemplate(_)));
    }

    #[test]
    fn treats_domains_localhost_and_host_port_as_addresses() {
        assert_eq!(
            parse_address_or_search_with_template("example.com/path", Some("invalid"))
                .unwrap()
                .as_str(),
            "https://example.com/path"
        );
        assert_eq!(
            parse_address_or_search_with_template("localhost", None)
                .unwrap()
                .as_str(),
            "https://localhost/"
        );
        assert_eq!(
            parse_address_or_search_with_template("devbox:3000/api", None)
                .unwrap()
                .as_str(),
            "https://devbox:3000/api"
        );
    }

    #[test]
    fn unwraps_ddg_redirect_links_and_blocks_non_http_targets() {
        let base = Url::parse("https://lite.duckduckgo.com/lite/?q=rust").unwrap();
        let resolved = resolve_http_url(
            &base,
            "//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F&rut=abc",
        )
        .unwrap();
        assert_eq!(resolved.as_str(), "https://www.rust-lang.org/");

        let bad = resolve_http_url(&base, "//duckduckgo.com/l/?uddg=javascript%3Aalert(1)");
        assert!(bad.is_none());
    }

    #[test]
    fn parses_content_type_and_charset() {
        let (mt, cs) = parse_content_type("Text/HTML; charset=\"ISO-8859-2\"");
        assert_eq!(mt, "text/html");
        assert_eq!(cs.as_deref(), Some("ISO-8859-2"));

        let (mt2, cs2) = parse_content_type("text/plain");
        assert_eq!(mt2, "text/plain");
        assert_eq!(cs2, None);
    }

    #[test]
    fn decodes_html_from_meta_charset_windows_1250_and_iso_8859_2() {
        let polish = "Zażółć gęślą jaźń";

        // <meta charset="windows-1250"> without HTTP header charset.
        let html_1250 = format!(
            "<html><head><meta charset=\"windows-1250\"></head><body>{polish}</body></html>"
        );
        let (bytes_1250, _, _) = encoding_rs::WINDOWS_1250.encode(&html_1250);
        let decoded_1250 = decode_body(&bytes_1250, "text/html", None);
        assert!(decoded_1250.contains(polish));

        // <meta http-equiv="Content-Type" content="text/html; charset=ISO-8859-2">
        let html_iso = format!(
            "<html><head><!-- <meta charset=\"utf-8\"> --><meta http-equiv=\"Content-Type\" content=\"text/html; charset=ISO-8859-2\"></head><body>{polish}</body></html>"
        );
        let (bytes_iso, _, _) = encoding_rs::ISO_8859_2.encode(&html_iso);
        let decoded_iso = decode_body(&bytes_iso, "text/html", None);
        assert!(decoded_iso.contains(polish));

        // HTTP header charset overrides <meta charset>.
        let header_wins = decode_body(&bytes_1250, "text/html", Some("windows-1250"));
        assert!(header_wins.contains(polish));
    }

    #[test]
    fn detects_duckduckgo_202_challenge() {
        let ddg_lite = Url::parse("https://lite.duckduckgo.com/lite/?q=rust").unwrap();
        let ddg_root = Url::parse("https://duckduckgo.com/?q=rust").unwrap();
        let other = Url::parse("https://example.com/status").unwrap();
        let lookalike = Url::parse("https://notduckduckgo.com/").unwrap();

        let err = check_response_status(202, &ddg_lite).unwrap_err();
        assert!(matches!(err, NetError::DuckDuckGoChallenge));
        assert!(err.to_string().contains("DuckDuckGo requires verification"));
        assert!(
            err.localized(Language::Pl)
                .contains("DuckDuckGo wymaga weryfikacji")
        );

        assert!(matches!(
            check_response_status(202, &ddg_root),
            Err(NetError::DuckDuckGoChallenge)
        ));
        assert!(check_response_status(200, &ddg_lite).is_ok());
        assert!(check_response_status(202, &other).is_ok());
        assert!(check_response_status(202, &lookalike).is_ok());
        assert!(matches!(
            check_response_status(404, &other),
            Err(NetError::HttpStatus { status: 404, .. })
        ));
    }

    #[test]
    fn cookie_jar_enforces_domain_public_suffix_and_secure_rules() {
        let jar = CookieJar::new();
        let https_url = Url::parse("https://app.example.com/path").unwrap();
        let http_url = Url::parse("http://app.example.com/path").unwrap();
        let sibling_url = Url::parse("https://other.example.com/").unwrap();
        let foreign_url = Url::parse("https://evil.org/").unwrap();

        jar.insert_header_value("sid=123; Domain=example.com; Secure; Path=/", &https_url);
        assert_eq!(jar.cookie_header_for(&https_url).as_deref(), Some("sid=123"));
        assert_eq!(
            jar.cookie_header_for(&sibling_url).as_deref(),
            Some("sid=123")
        );
        // Secure cookie must NOT be sent over HTTP.
        assert_eq!(jar.cookie_header_for(&http_url), None);
        assert_eq!(jar.cookie_header_for(&foreign_url), None);

        // Public suffix domain cookies must be rejected.
        let uk_url = Url::parse("https://shop.co.uk/").unwrap();
        let uk_other = Url::parse("https://bank.co.uk/").unwrap();
        jar.insert_header_value("bad=1; Domain=co.uk; Path=/", &uk_url);
        assert_eq!(jar.cookie_header_for(&uk_url), None);
        assert_eq!(jar.cookie_header_for(&uk_other), None);

        let pl_url = Url::parse("https://news.com.pl/").unwrap();
        jar.insert_header_value("bad2=1; Domain=com.pl; Path=/", &pl_url);
        assert_eq!(jar.cookie_header_for(&pl_url), None);
    }

    #[test]
    fn cookie_jar_persists_only_persistent_cookies_with_0600_and_reports_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cookies");

        // Missing file loads as empty jar.
        assert!(CookieJar::load(&path).is_ok());

        let jar = CookieJar::new();
        let url = Url::parse("https://example.com/").unwrap();
        jar.insert_header_value("session_only=abc; Path=/", &url);
        jar.insert_header_value(
            "persist=xyz; Path=/; Expires=Tue, 03 Aug 2100 00:00:00 GMT",
            &url,
        );

        jar.save(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = CookieJar::load(&path).unwrap();
        let header = reloaded.cookie_header_for(&url).unwrap();
        assert!(header.contains("persist=xyz"));
        assert!(!header.contains("session_only=abc"));

        // Corrupted file returns error and does not wipe the file.
        fs::write(&path, b"{not valid json").unwrap();
        assert!(matches!(
            CookieJar::load(&path),
            Err(NetError::CorruptedCookies { .. })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not valid json");
    }

    #[test]
    fn post_redirect_303_becomes_get_and_307_blocks_cross_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            // Request 1: POST /step1 -> 303 /done
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("POST /step1 "));
                let _ = s.write_all(
                    b"HTTP/1.1 303 See Other\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            // Request 2: GET /done -> 200 OK
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /done "));
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
            // Request 3: POST /cross -> 307 to another origin
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://other.invalid/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let client = HttpClient::new().unwrap();
        let req_303 = FormRequest {
            method: FormMethod::Post,
            url: Url::parse(&format!("http://{addr}/step1")).unwrap(),
            body: Some("a=1".into()),
            source_url: Url::parse(&format!("http://{addr}/")).unwrap(),
            has_password: false,
        };
        let resp = client.submit(&req_303).unwrap();
        assert_eq!(resp.body, "ok");
        assert_eq!(resp.final_url.path(), "/done");

        let req_307 = FormRequest {
            method: FormMethod::Post,
            url: Url::parse(&format!("http://{addr}/cross")).unwrap(),
            body: Some("secret=1".into()),
            source_url: Url::parse(&format!("http://{addr}/")).unwrap(),
            has_password: false,
        };
        let err = client.submit(&req_307).unwrap_err();
        assert!(matches!(err, NetError::CrossOriginPostRedirect { .. }));

        let _ = server.join();
    }

    #[test]
    fn sanitizes_hostile_download_filenames_and_parses_content_disposition() {
        assert_eq!(sanitize_download_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_download_filename("C:\\evil\\run.sh"), "run.sh");
        assert_eq!(sanitize_download_filename("...bashrc"), "bashrc");
        assert_eq!(sanitize_download_filename(".hidden"), "hidden");
        assert_eq!(sanitize_download_filename(".."), "download");
        assert_eq!(sanitize_download_filename("///"), "download");
        assert_eq!(
            sanitize_download_filename("bad\x1b[31m\x00\nname.txt"),
            "bad[31m name.txt"
        );

        let url = Url::parse("https://example.com/files/report%202026.pdf").unwrap();
        assert_eq!(derive_download_filename(None, &url), "report 2026.pdf");
        assert_eq!(
            derive_download_filename(
                Some("attachment; filename=\"../../.evil.bin\""),
                &url
            ),
            "evil.bin"
        );
        assert_eq!(
            derive_download_filename(
                Some("attachment; filename=\"fallback.txt\"; filename*=UTF-8''za%C5%BC%C3%B3%C5%82%C4%87.pdf"),
                &url
            ),
            "zażółć.pdf"
        );
    }

    #[test]
    fn fetch_offers_download_for_attachment_and_binary_and_streams_without_overwriting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            // 1. Fetch on attachment HTML -> triggers DownloadRequired
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Disposition: attachment; filename=\"../.secret.txt\"\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                );
            }
            // 2. Actual download #1
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                );
            }
            // 3. Actual download #2 (must NOT overwrite existing file)
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld",
                );
            }
            // 4. Download exceeding size limit (must delete incomplete file)
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n0123456789ABCDEF",
                );
            }
        });

        let client = HttpClient::new().unwrap();
        let url = Url::parse(&format!("http://{addr}/file")).unwrap();

        let err = client.fetch(&url).unwrap_err();
        let NetError::DownloadRequired(offer) = err else {
            panic!("expected DownloadRequired, got {err:?}");
        };
        assert_eq!(offer.filename, "secret.txt");
        assert_eq!(offer.content_length, Some(5));

        let tmp = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);

        let (p1, n1) = client
            .download_to_dir(&url, &offer.filename, tmp.path(), 1024, &cancel, |_, _| {})
            .unwrap();
        assert_eq!(n1, 5);
        assert_eq!(p1.file_name().unwrap(), "secret.txt");
        assert_eq!(fs::read(&p1).unwrap(), b"hello");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o111, 0, "downloaded file must not be executable");
        }

        // Second download with same filename creates secret-1.txt and preserves secret.txt.
        let (p2, n2) = client
            .download_to_dir(&url, &offer.filename, tmp.path(), 1024, &cancel, |_, _| {})
            .unwrap();
        assert_eq!(n2, 5);
        assert_eq!(p2.file_name().unwrap(), "secret-1.txt");
        assert_eq!(fs::read(&p1).unwrap(), b"hello");
        assert_eq!(fs::read(&p2).unwrap(), b"world");

        // Size limit exceeded -> returns DownloadTooLarge and removes incomplete file.
        let limit_err = client
            .download_to_dir(&url, "too-big.bin", tmp.path(), 8, &cancel, |_, _| {})
            .unwrap_err();
        assert!(matches!(limit_err, NetError::DownloadTooLarge { .. }));
        assert!(!tmp.path().join("too-big.bin").exists());

        // Non-http scheme rejected before any network call.
        let bad_url = Url::parse("file:///etc/passwd").unwrap();
        assert!(matches!(
            client.download_to_dir(&bad_url, "passwd", tmp.path(), 1024, &cancel, |_, _| {}),
            Err(NetError::UnsupportedScheme(_))
        ));

        let _ = server.join();
    }

    #[test]
    fn fetch_bytes_enforces_scheme_cookies_redirects_and_size_limit() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            // 1. Set cookie and redirect to /img
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 302 Found\r\nSet-Cookie: sid=ok; Path=/\r\nLocation: /img\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            // 2. Serve /img only if cookie was sent
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.contains("sid=ok") {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDATA",
                    );
                } else {
                    let _ = s.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
            // 3. Oversized response without Content-Length
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n0123456789",
                );
            }
        });

        let client = HttpClient::new().unwrap();
        let bad = Url::parse("file:///etc/passwd").unwrap();
        assert!(matches!(
            client.fetch_bytes(&bad, 1024),
            Err(NetError::UnsupportedScheme(_))
        ));

        let start = Url::parse(&format!("http://{addr}/start")).unwrap();
        assert_eq!(client.fetch_bytes(&start, 1024).unwrap(), b"DATA");

        let big = Url::parse(&format!("http://{addr}/big")).unwrap();
        assert!(matches!(
            client.fetch_bytes(&big, 5),
            Err(NetError::ResponseTooLarge { limit_bytes: 5 })
        ));

        let _ = server.join();
    }
}
