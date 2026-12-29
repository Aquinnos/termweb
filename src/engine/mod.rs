pub mod firefox;
pub mod static_html;

use std::fmt;
use url::{Url, form_urlencoded};

use crate::i18n::Language;
use crate::net::NetError;
use crate::sanitize::sanitize_inline;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    Text(String),
    Link { text: String, url: Url },
    Clickable { text: String, dom_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMethod {
    Get,
    Post,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormEnctype {
    UrlEncoded,
    Multipart,
    TextPlain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Password,
    Hidden,
    Checkbox { checked: bool },
    Radio { checked: bool },
    Select { options: Vec<SelectOption> },
    TextArea,
    Submit,
    Button,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub label: String,
    pub value: String,
    pub kind: FieldKind,
    pub disabled: bool,
    pub dom_id: Option<String>,
    /// Masked password length for live JS pages where plaintext is never kept in memory.
    pub password_len: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    pub method: FormMethod,
    pub action: Url,
    pub enctype: FormEnctype,
    pub fields: Vec<Field>,
    /// True for synthetic groups of standalone controls outside any `<form>` in JS mode.
    pub is_implicit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormRequest {
    pub method: FormMethod,
    pub url: Url,
    pub body: Option<String>,
    pub source_url: Url,
    pub has_password: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCell {
    pub spans: Vec<Span>,
    pub is_header: bool,
    pub colspan: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRow {
    pub cells: Vec<TableCell>,
    /// True when the row is inside `<thead>` or every non-empty cell in the row is a `<th>`.
    pub is_header: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub caption: Option<Vec<Span>>,
    pub rows: Vec<TableRow>,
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
    Field {
        form: usize,
        field: usize,
    },
    Table(Table),
    Rule,
    EmptyNotice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub url: Url,
    pub title: String,
    pub blocks: Vec<Block>,
    /// Extracted content-only blocks for reader mode, or `None` if no isolated content was found.
    pub reader_blocks: Option<Vec<Block>>,
    pub forms: Vec<Form>,
    /// Monotonic DOM snapshot token for live JS pages, used to reject stale interactions.
    pub snapshot_id: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
pub enum JsAction {
    Click {
        dom_id: String,
    },
    TypeText {
        dom_id: String,
        text: String,
        is_password: bool,
        submit_enter: bool,
    },
    SelectOption {
        dom_id: String,
        index: usize,
    },
}

impl fmt::Debug for JsAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsAction::Click { dom_id } => f.debug_struct("Click").field("dom_id", dom_id).finish(),
            JsAction::TypeText {
                dom_id,
                text,
                is_password,
                submit_enter,
            } => f
                .debug_struct("TypeText")
                .field("dom_id", dom_id)
                .field("text", if *is_password { &"[masked]" } else { text })
                .field("is_password", is_password)
                .field("submit_enter", submit_enter)
                .finish(),
            JsAction::SelectOption { dom_id, index } => f
                .debug_struct("SelectOption")
                .field("dom_id", dom_id)
                .field("index", index)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsInteractionOutcome {
    Updated(Page),
    Stale { page: Page, reason: String },
}

impl Page {
    /// Returns reader-mode blocks when enabled and available, otherwise full page blocks.
    pub fn active_blocks(&self, reader_mode: bool) -> &[Block] {
        if reader_mode
            && let Some(ref reader_blocks) = self.reader_blocks
        {
            return reader_blocks;
        }
        &self.blocks
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormError {
    SubmitNotSupported,
    MultipartUnsupported,
    FileUploadUnsupported,
    InsecurePasswordSubmit,
    OptionNotFound,
    HttpSubmitDisabledInJs,
}

impl FormError {
    pub fn localized(self, lang: Language) -> &'static str {
        match (lang, self) {
            (Language::En, FormError::SubmitNotSupported) => {
                "Form submission is not supported by this engine"
            }
            (Language::Pl, FormError::SubmitNotSupported) => {
                "Wysyłanie formularzy nie jest obsługiwane przez ten silnik"
            }
            (Language::En, FormError::MultipartUnsupported) => {
                "multipart/form-data forms are not supported"
            }
            (Language::Pl, FormError::MultipartUnsupported) => {
                "Formularze multipart/form-data nie są obsługiwane"
            }
            (Language::En, FormError::FileUploadUnsupported) => {
                "File uploads in forms are not supported"
            }
            (Language::Pl, FormError::FileUploadUnsupported) => {
                "Wysyłanie plików w formularzach nie jest obsługiwane"
            }
            (Language::En, FormError::InsecurePasswordSubmit) => {
                "For security reasons, password forms cannot be submitted over HTTP"
            }
            (Language::Pl, FormError::InsecurePasswordSubmit) => {
                "Ze względów bezpieczeństwa formularz z hasłem nie może być wysłany przez HTTP"
            }
            (Language::En, FormError::OptionNotFound) => {
                "Selected option no longer exists in the list"
            }
            (Language::Pl, FormError::OptionNotFound) => {
                "Wybrana opcja nie istnieje już na liście"
            }
            (Language::En, FormError::HttpSubmitDisabledInJs) => {
                "HTTP form submission is not used in Firefox (JS) mode"
            }
            (Language::Pl, FormError::HttpSubmitDisabledInJs) => {
                "Wysyłanie formularzy przez HTTP nie jest używane w trybie Firefox (JS)"
            }
        }
    }
}

#[derive(Debug)]
pub enum EngineError {
    Net(NetError),
    Browser(String),
    FirefoxNotFound,
    FirefoxShuttingDown,
    FirefoxNoSession,
    FirefoxNoTabContext,
    FirefoxClosed,
    FirefoxTimeout(String),
    FirefoxPasswordInput,
    JsInteractionUnsupported,
    Form(FormError),
    #[allow(dead_code)] // Reserved for engine-specific parse errors.
    Parse(String),
}

impl EngineError {
    pub fn localized(&self, lang: Language) -> String {
        match (lang, self) {
            (_, EngineError::Net(err)) => err.localized(lang),
            (_, EngineError::Browser(msg)) => format!("Firefox: {}", sanitize_inline(msg)),
            (Language::En, EngineError::FirefoxNotFound) => {
                "Firefox: browser not found (firefox or firefox-esr) in PATH".to_owned()
            }
            (Language::Pl, EngineError::FirefoxNotFound) => {
                "Firefox: nie znaleziono przeglądarki Firefox (firefox ani firefox-esr) w PATH"
                    .to_owned()
            }
            (Language::En, EngineError::FirefoxShuttingDown) => {
                "Firefox: browser is shutting down".to_owned()
            }
            (Language::Pl, EngineError::FirefoxShuttingDown) => {
                "Firefox: przeglądarka jest zamykana".to_owned()
            }
            (Language::En, EngineError::FirefoxNoSession) => {
                "Firefox: no active session — reload the page".to_owned()
            }
            (Language::Pl, EngineError::FirefoxNoSession) => {
                "Firefox: brak aktywnej sesji — przeładuj stronę".to_owned()
            }
            (Language::En, EngineError::FirefoxNoTabContext) => {
                "Firefox: no active tab context — reload the page".to_owned()
            }
            (Language::Pl, EngineError::FirefoxNoTabContext) => {
                "Firefox: brak aktywnego kontekstu karty — przeładuj stronę".to_owned()
            }
            (Language::En, EngineError::FirefoxClosed) => {
                "Firefox: WebDriver BiDi connection closed".to_owned()
            }
            (Language::Pl, EngineError::FirefoxClosed) => {
                "Firefox: zamknięto połączenie WebDriver BiDi".to_owned()
            }
            (Language::En, EngineError::FirefoxTimeout(detail)) => {
                format!("Firefox: timed out ({})", sanitize_inline(detail))
            }
            (Language::Pl, EngineError::FirefoxTimeout(detail)) => {
                format!(
                    "Firefox: przekroczono limit czasu ({})",
                    sanitize_inline(detail)
                )
            }
            (Language::En, EngineError::FirefoxPasswordInput) => {
                "Firefox: failed to type password into form field".to_owned()
            }
            (Language::Pl, EngineError::FirefoxPasswordInput) => {
                "Firefox: błąd wpisywania hasła w polu formularza".to_owned()
            }
            (Language::En, EngineError::JsInteractionUnsupported) => {
                "Firefox: JS interaction is not supported by this engine".to_owned()
            }
            (Language::Pl, EngineError::JsInteractionUnsupported) => {
                "Firefox: interakcja w trybie JS nie jest obsługiwana przez ten silnik".to_owned()
            }
            (Language::En, EngineError::Form(err)) => format!("Form: {}", err.localized(lang)),
            (Language::Pl, EngineError::Form(err)) => {
                format!("Formularz: {}", err.localized(lang))
            }
            (Language::En, EngineError::Parse(msg)) => {
                format!("Page parse error: {}", sanitize_inline(msg))
            }
            (Language::Pl, EngineError::Parse(msg)) => {
                format!("Błąd parsowania strony: {}", sanitize_inline(msg))
            }
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.localized(Language::En))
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

    fn load_in_tab(&self, _tab_id: u64, url: &Url) -> Result<Page, EngineError> {
        self.load(url)
    }

    fn submit(&self, _request: &FormRequest) -> Result<Page, EngineError> {
        Err(EngineError::Form(FormError::SubmitNotSupported))
    }

    fn interact(
        &self,
        _tab_id: u64,
        _snapshot_id: u64,
        _action: &JsAction,
    ) -> Result<JsInteractionOutcome, EngineError> {
        Err(EngineError::JsInteractionUnsupported)
    }

    fn close_tab(&self, _tab_id: u64) {}
}

/// Builds a browser-compliant HTTP GET or POST request from a parsed [`Form`] and optional
/// activated submit button index.
///
/// Follows HTML form submission rules: skips disabled fields, fields without a name,
/// unchecked checkboxes/radios, and non-activated submit buttons. Rejects `multipart/form-data`,
/// file inputs, non-HTTP(S) actions, and sending passwords over unencrypted HTTP.
pub fn build_form_request(
    form: &Form,
    submit_field: Option<usize>,
    source_url: &Url,
) -> Result<FormRequest, EngineError> {
    if !matches!(form.action.scheme(), "http" | "https") {
        return Err(EngineError::Net(NetError::UnsupportedScheme(
            form.action.scheme().to_string(),
        )));
    }

    if form.enctype == FormEnctype::Multipart {
        return Err(EngineError::Form(FormError::MultipartUnsupported));
    }

    if form
        .fields
        .iter()
        .any(|f| !f.disabled && matches!(f.kind, FieldKind::File))
    {
        return Err(EngineError::Form(FormError::FileUploadUnsupported));
    }

    let has_password = form
        .fields
        .iter()
        .any(|f| !f.disabled && matches!(f.kind, FieldKind::Password));

    if has_password && form.action.scheme() != "https" {
        return Err(EngineError::Form(FormError::InsecurePasswordSubmit));
    }

    let mut serializer = form_urlencoded::Serializer::new(String::new());
    for (idx, field) in form.fields.iter().enumerate() {
        if field.disabled || field.name.is_empty() {
            continue;
        }
        match &field.kind {
            FieldKind::Text
            | FieldKind::Password
            | FieldKind::Hidden
            | FieldKind::TextArea
            | FieldKind::Select { .. } => {
                serializer.append_pair(&field.name, &field.value);
            }
            FieldKind::Checkbox { checked } | FieldKind::Radio { checked } => {
                if *checked {
                    serializer.append_pair(&field.name, &field.value);
                }
            }
            FieldKind::Submit => {
                if submit_field == Some(idx) {
                    serializer.append_pair(&field.name, &field.value);
                }
            }
            FieldKind::Button | FieldKind::File => {}
        }
    }
    let encoded = serializer.finish();

    match form.method {
        FormMethod::Get => {
            let mut url = form.action.clone();
            if encoded.is_empty() {
                url.set_query(None);
            } else {
                url.set_query(Some(&encoded));
            }
            Ok(FormRequest {
                method: FormMethod::Get,
                url,
                body: None,
                source_url: source_url.clone(),
                has_password,
            })
        }
        FormMethod::Post => Ok(FormRequest {
            method: FormMethod::Post,
            url: form.action.clone(),
            body: Some(encoded),
            source_url: source_url.clone(),
            has_password,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_source() -> Url {
        Url::parse("https://example.com/login").unwrap()
    }

    #[test]
    fn builds_get_and_post_requests_following_browser_rules() {
        let form = Form {
            method: FormMethod::Post,
            action: Url::parse("https://example.com/submit").unwrap(),
            enctype: FormEnctype::UrlEncoded,
            is_implicit: false,
            fields: vec![
                Field {
                    name: "user".into(),
                    label: "User".into(),
                    value: "jan kowalski".into(),
                    kind: FieldKind::Text,
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "token".into(),
                    label: String::new(),
                    value: "abc".into(),
                    kind: FieldKind::Hidden,
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "agree".into(),
                    label: "Agree".into(),
                    value: "yes".into(),
                    kind: FieldKind::Checkbox { checked: true },
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "opt_out".into(),
                    label: "Opt out".into(),
                    value: "1".into(),
                    kind: FieldKind::Checkbox { checked: false },
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "plan".into(),
                    label: "Free".into(),
                    value: "free".into(),
                    kind: FieldKind::Radio { checked: false },
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "plan".into(),
                    label: "Pro".into(),
                    value: "pro".into(),
                    kind: FieldKind::Radio { checked: true },
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "ignored".into(),
                    label: "Disabled".into(),
                    value: "nope".into(),
                    kind: FieldKind::Text,
                    disabled: true,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "btn".into(),
                    label: "Save".into(),
                    value: "save".into(),
                    kind: FieldKind::Submit,
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
                Field {
                    name: "btn".into(),
                    label: "Delete".into(),
                    value: "delete".into(),
                    kind: FieldKind::Submit,
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                },
            ],
        };

        let post = build_form_request(&form, Some(7), &sample_source()).unwrap();
        assert_eq!(post.method, FormMethod::Post);
        assert_eq!(post.url.as_str(), "https://example.com/submit");
        assert_eq!(
            post.body.as_deref(),
            Some("user=jan+kowalski&token=abc&agree=yes&plan=pro&btn=save")
        );
        assert!(!post.has_password);

        let mut get_form = form;
        get_form.method = FormMethod::Get;
        let get = build_form_request(&get_form, None, &sample_source()).unwrap();
        assert_eq!(get.method, FormMethod::Get);
        assert_eq!(get.body, None);
        assert_eq!(
            get.url.as_str(),
            "https://example.com/submit?user=jan+kowalski&token=abc&agree=yes&plan=pro"
        );
    }

    #[test]
    fn rejects_multipart_file_inputs_and_password_over_http() {
        let multipart = Form {
            method: FormMethod::Post,
            action: Url::parse("https://example.com/upload").unwrap(),
            enctype: FormEnctype::Multipart,
            is_implicit: false,
            fields: vec![],
        };
        let err = build_form_request(&multipart, None, &sample_source()).unwrap_err();
        assert!(err.to_string().contains("multipart/form-data"));

        let file_form = Form {
            method: FormMethod::Post,
            action: Url::parse("https://example.com/upload").unwrap(),
            enctype: FormEnctype::UrlEncoded,
            is_implicit: false,
            fields: vec![Field {
                name: "f".into(),
                label: "File".into(),
                value: String::new(),
                kind: FieldKind::File,
                disabled: false,
                dom_id: None,
                password_len: None,
            }],
        };
        let err = build_form_request(&file_form, None, &sample_source()).unwrap_err();
        assert!(err.to_string().contains("File uploads"));
        assert!(err.localized(Language::Pl).contains("plików"));

        let insecure_pw = Form {
            method: FormMethod::Post,
            action: Url::parse("http://example.com/login").unwrap(),
            enctype: FormEnctype::UrlEncoded,
            is_implicit: false,
            fields: vec![Field {
                name: "pw".into(),
                label: "Password".into(),
                value: "secret".into(),
                kind: FieldKind::Password,
                disabled: false,
                dom_id: None,
                password_len: None,
            }],
        };
        let err = build_form_request(&insecure_pw, None, &sample_source()).unwrap_err();
        assert!(err.to_string().contains("HTTP"));
    }

    #[test]
    fn js_action_debug_masks_password_text() {
        let secret = "S3cr3tP@ssw0rd!";
        let action = JsAction::TypeText {
            dom_id: "5".into(),
            text: secret.into(),
            is_password: true,
            submit_enter: false,
        };
        let dbg = format!("{action:?}");
        assert!(dbg.contains("[masked]"));
        assert!(!dbg.contains(secret));
    }
}
