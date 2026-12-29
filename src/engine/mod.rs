pub mod firefox;
pub mod static_html;

use std::fmt;
use url::{Url, form_urlencoded};

use crate::net::NetError;
use crate::sanitize::sanitize_inline;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    Text(String),
    Link { text: String, url: Url },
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
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub label: String,
    pub value: String,
    pub kind: FieldKind,
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    pub method: FormMethod,
    pub action: Url,
    pub enctype: FormEnctype,
    pub fields: Vec<Field>,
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
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub url: Url,
    pub title: String,
    pub blocks: Vec<Block>,
    /// Extracted content-only blocks for reader mode, or `None` if no isolated content was found.
    pub reader_blocks: Option<Vec<Block>>,
    pub forms: Vec<Form>,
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

#[derive(Debug)]
pub enum EngineError {
    Net(NetError),
    Browser(String),
    Form(String),
    #[allow(dead_code)] // Reserved for engine-specific parse errors.
    Parse(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Net(err) => write!(f, "{err}"),
            EngineError::Browser(msg) => write!(f, "Firefox: {}", sanitize_inline(msg)),
            EngineError::Form(msg) => write!(f, "Formularz: {}", sanitize_inline(msg)),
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

    fn submit(&self, _request: &FormRequest) -> Result<Page, EngineError> {
        Err(EngineError::Form(
            "Wysyłanie formularzy nie jest obsługiwane przez ten silnik".to_string(),
        ))
    }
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
        return Err(EngineError::Form(
            "Formularze multipart/form-data nie są obsługiwane".to_string(),
        ));
    }

    if form
        .fields
        .iter()
        .any(|f| !f.disabled && matches!(f.kind, FieldKind::File))
    {
        return Err(EngineError::Form(
            "Wysyłanie plików w formularzach nie jest obsługiwane".to_string(),
        ));
    }

    let has_password = form
        .fields
        .iter()
        .any(|f| !f.disabled && matches!(f.kind, FieldKind::Password));

    if has_password && form.action.scheme() != "https" {
        return Err(EngineError::Form(
            "Ze względów bezpieczeństwa formularz z hasłem nie może być wysłany przez HTTP"
                .to_string(),
        ));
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
            FieldKind::File => {}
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
            fields: vec![
                Field {
                    name: "user".into(),
                    label: "User".into(),
                    value: "jan kowalski".into(),
                    kind: FieldKind::Text,
                    disabled: false,
                },
                Field {
                    name: "token".into(),
                    label: String::new(),
                    value: "abc".into(),
                    kind: FieldKind::Hidden,
                    disabled: false,
                },
                Field {
                    name: "agree".into(),
                    label: "Agree".into(),
                    value: "yes".into(),
                    kind: FieldKind::Checkbox { checked: true },
                    disabled: false,
                },
                Field {
                    name: "opt_out".into(),
                    label: "Opt out".into(),
                    value: "1".into(),
                    kind: FieldKind::Checkbox { checked: false },
                    disabled: false,
                },
                Field {
                    name: "plan".into(),
                    label: "Free".into(),
                    value: "free".into(),
                    kind: FieldKind::Radio { checked: false },
                    disabled: false,
                },
                Field {
                    name: "plan".into(),
                    label: "Pro".into(),
                    value: "pro".into(),
                    kind: FieldKind::Radio { checked: true },
                    disabled: false,
                },
                Field {
                    name: "ignored".into(),
                    label: "Disabled".into(),
                    value: "nope".into(),
                    kind: FieldKind::Text,
                    disabled: true,
                },
                Field {
                    name: "btn".into(),
                    label: "Save".into(),
                    value: "save".into(),
                    kind: FieldKind::Submit,
                    disabled: false,
                },
                Field {
                    name: "btn".into(),
                    label: "Delete".into(),
                    value: "delete".into(),
                    kind: FieldKind::Submit,
                    disabled: false,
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
            fields: vec![],
        };
        let err = build_form_request(&multipart, None, &sample_source()).unwrap_err();
        assert!(err.to_string().contains("multipart/form-data"));

        let file_form = Form {
            method: FormMethod::Post,
            action: Url::parse("https://example.com/upload").unwrap(),
            enctype: FormEnctype::UrlEncoded,
            fields: vec![Field {
                name: "f".into(),
                label: "File".into(),
                value: String::new(),
                kind: FieldKind::File,
                disabled: false,
            }],
        };
        let err = build_form_request(&file_form, None, &sample_source()).unwrap_err();
        assert!(err.to_string().contains("plików"));

        let insecure_pw = Form {
            method: FormMethod::Post,
            action: Url::parse("http://example.com/login").unwrap(),
            enctype: FormEnctype::UrlEncoded,
            fields: vec![Field {
                name: "pw".into(),
                label: "Hasło".into(),
                value: "secret".into(),
                kind: FieldKind::Password,
                disabled: false,
            }],
        };
        let err = build_form_request(&insecure_pw, None, &sample_source()).unwrap_err();
        assert!(err.to_string().contains("HTTP"));
    }
}
