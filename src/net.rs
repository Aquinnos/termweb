use std::env;
use std::fmt;
use std::io::Read;
use std::time::Duration;

use encoding_rs::Encoding;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::redirect::Policy;
use url::{Url, form_urlencoded};

use crate::sanitize::sanitize_inline;

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REDIRECTS: usize = 10;
pub(crate) const MAX_BODY_BYTES: usize = 5 * 1024 * 1024; // 5 MiB after decompression
const DEFAULT_SEARCH_TEMPLATE: &str = "https://lite.duckduckgo.com/lite/?q={}";
const SEARCH_ENV_VAR: &str = "TERMWEB_SEARCH";

#[derive(Debug)]
pub enum NetError {
    InvalidUrl(String),
    UnsupportedScheme(String),
    Http(String),
    HttpStatus { status: u16, url: Url },
    DuckDuckGoChallenge,
    InvalidSearchTemplate(String),
    UnsupportedContentType(String),
    ResponseTooLarge { limit_bytes: usize },
    Io(std::io::Error),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::InvalidUrl(msg) => {
                write!(f, "Nieprawidłowy adres URL: {}", sanitize_inline(msg))
            }
            NetError::UnsupportedScheme(scheme) => {
                write!(f, "Nieobsługiwany schemat URL: {}", sanitize_inline(scheme))
            }
            NetError::Http(msg) => write!(f, "Błąd sieci: {}", sanitize_inline(msg)),
            NetError::HttpStatus { status, url } => {
                write!(
                    f,
                    "Serwer zwrócił kod HTTP {status} dla {}",
                    sanitize_inline(url.as_str())
                )
            }
            NetError::DuckDuckGoChallenge => {
                write!(
                    f,
                    "DuckDuckGo wymaga weryfikacji (HTTP 202) — spróbuj później lub wpisz adres strony"
                )
            }
            NetError::InvalidSearchTemplate(msg) => {
                write!(
                    f,
                    "Nieprawidłowy szablon wyszukiwarki ({SEARCH_ENV_VAR}): {}",
                    sanitize_inline(msg)
                )
            }
            NetError::UnsupportedContentType(ct) => {
                write!(f, "Nieobsługiwany typ treści: {}", sanitize_inline(ct))
            }
            NetError::ResponseTooLarge { limit_bytes } => {
                write!(
                    f,
                    "Odpowiedź przekracza limit rozmiaru ({} MiB)",
                    limit_bytes / (1024 * 1024)
                )
            }
            NetError::Io(err) => {
                write!(
                    f,
                    "Błąd odczytu odpowiedzi: {}",
                    sanitize_inline(&err.to_string())
                )
            }
        }
    }
}

impl std::error::Error for NetError {}

#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub final_url: Url,
    pub content_type: String,
    pub body: String,
}

pub struct HttpClient {
    client: Client,
}

impl HttpClient {
    pub fn new() -> Result<Self, NetError> {
        let redirect_policy = Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("przekroczono limit przekierowań");
            }
            let scheme = attempt.url().scheme();
            if scheme != "http" && scheme != "https" {
                return attempt.error("niedozwolony schemat w przekierowaniu");
            }
            attempt.follow()
        });

        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(redirect_policy)
            .user_agent("termweb/0.1")
            .build()
            .map_err(|e| NetError::Http(e.to_string()))?;

        Ok(Self { client })
    }

    pub fn fetch(&self, url: &Url) -> Result<FetchResponse, NetError> {
        validate_scheme(url)?;

        let response = self
            .client
            .get(url.clone())
            .header(ACCEPT, "text/html, application/xhtml+xml, text/plain;q=0.9")
            .send()
            .map_err(|e| NetError::Http(e.to_string()))?;

        let final_url = response.url().clone();
        validate_scheme(&final_url)?;

        check_response_status(response.status().as_u16(), &final_url)?;

        let content_type_header = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        let (media_type, charset) = parse_content_type(content_type_header);
        if !is_allowed_media_type(&media_type) {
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

        let encoding = charset
            .as_deref()
            .and_then(|label| Encoding::for_label(label.as_bytes()))
            .unwrap_or(encoding_rs::UTF_8);

        let (decoded, _, _) = encoding.decode(&buf);

        Ok(FetchResponse {
            final_url,
            content_type: media_type,
            body: decoded.into_owned(),
        })
    }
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
/// Uses `TERMWEB_SEARCH` (template containing `{}`) when set, otherwise defaults to
/// DuckDuckGo Lite (`https://lite.duckduckgo.com/lite/?q={}`).
pub fn parse_address_or_search(input: &str) -> Result<Url, NetError> {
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

    match env::var(SEARCH_ENV_VAR) {
        Ok(template) => build_search_url(trimmed, Some(&template)),
        Err(env::VarError::NotPresent) => build_search_url(trimmed, None),
        Err(env::VarError::NotUnicode(_)) => Err(NetError::InvalidSearchTemplate(
            "wartość nie jest poprawnym UTF-8".to_string(),
        )),
    }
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
    fn supports_host_with_port_without_scheme() {
        let url = parse_user_url("localhost:8080/status").unwrap();
        assert_eq!(url.as_str(), "https://localhost:8080/status");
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
    fn detects_duckduckgo_202_challenge() {
        let ddg_lite = Url::parse("https://lite.duckduckgo.com/lite/?q=rust").unwrap();
        let ddg_root = Url::parse("https://duckduckgo.com/?q=rust").unwrap();
        let other = Url::parse("https://example.com/status").unwrap();
        let lookalike = Url::parse("https://notduckduckgo.com/").unwrap();

        let err = check_response_status(202, &ddg_lite).unwrap_err();
        assert!(matches!(err, NetError::DuckDuckGoChallenge));
        assert!(err.to_string().contains("DuckDuckGo wymaga weryfikacji"));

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
}
