use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use scraper::{ElementRef, Html, Node, Selector};
use url::Url;

use crate::engine::{
    Block, Engine, EngineError, Field, FieldKind, Form, FormEnctype, FormMethod, FormRequest, Page,
    SelectOption, Span, Table, TableCell, TableRow,
};
use crate::net::{CookieJar, HttpClient, resolve_http_url};
use crate::sanitize::{sanitize_inline, sanitize_text};

const EMPTY_PAGE_MESSAGE: &str =
    "Nie znaleziono treści do wyświetlenia. Strona może wymagać JavaScriptu.";
pub(crate) const MAX_TABLE_COLS: usize = 64;
const MAX_TABLE_ROWS: usize = 1000;
const MAX_TABLE_CELLS: usize = 20_000;
const MAX_TABLE_SCAN_NODES: usize = 4096;

pub struct StaticHtml {
    client: Arc<HttpClient>,
}

impl StaticHtml {
    #[cfg(test)]
    pub fn new() -> Result<Self, EngineError> {
        let client = Arc::new(HttpClient::new()?);
        Ok(Self { client })
    }

    pub fn with_cookies(cookies: Arc<CookieJar>) -> Result<Self, EngineError> {
        let client = Arc::new(HttpClient::with_cookies(cookies)?);
        Ok(Self { client })
    }

    pub fn client(&self) -> Arc<HttpClient> {
        Arc::clone(&self.client)
    }

    pub fn save_cookies(&self, path: &Path) -> Result<(), EngineError> {
        self.client.cookies().save(path)?;
        Ok(())
    }
}

impl Engine for StaticHtml {
    fn load(&self, url: &Url) -> Result<Page, EngineError> {
        let response = self.client.fetch(url)?;
        if response.content_type == "text/plain" {
            Ok(parse_plain_text(&response.body, &response.final_url))
        } else {
            Ok(parse_html(&response.body, &response.final_url))
        }
    }

    fn submit(&self, request: &FormRequest) -> Result<Page, EngineError> {
        let response = self.client.submit(request)?;
        if response.content_type == "text/plain" {
            Ok(parse_plain_text(&response.body, &response.final_url))
        } else {
            Ok(parse_html(&response.body, &response.final_url))
        }
    }
}

pub fn parse_plain_text(body: &str, page_url: &Url) -> Page {
    let title = sanitize_inline(page_url.as_str());
    let clean = sanitize_text(body);
    let blocks = if clean.trim().is_empty() {
        vec![Block::Paragraph(vec![Span::Text(
            EMPTY_PAGE_MESSAGE.to_string(),
        )])]
    } else {
        vec![Block::Preformatted(clean)]
    };

    Page {
        url: page_url.clone(),
        title,
        blocks,
        reader_blocks: None,
        forms: Vec::new(),
        snapshot_id: None,
    }
}

pub fn parse_html(html: &str, page_url: &Url) -> Page {
    parse_html_inner(html, page_url, None)
}

pub fn parse_html_with_js_snapshot(html: &str, page_url: &Url, snapshot_id: u64) -> Page {
    parse_html_inner(html, page_url, Some(snapshot_id))
}

fn parse_html_inner(html: &str, page_url: &Url, js_snapshot: Option<u64>) -> Page {
    let document = Html::parse_document(html);
    let title = extract_title(&document).unwrap_or_else(|| sanitize_inline(page_url.as_str()));
    let base_url = extract_base_url(&document, page_url);
    let labels_by_for = collect_labels_by_for(&document);

    let start_el = find_body(&document).unwrap_or_else(|| document.root_element());
    let reader_strategy = detect_reader_strategy(start_el);
    let mut walker = DomWalker::new(
        base_url,
        page_url.clone(),
        labels_by_for,
        reader_strategy,
        js_snapshot,
    );
    walker.walk(start_el);

    let mut blocks = walker.blocks;
    if blocks.is_empty() {
        blocks.push(Block::Paragraph(vec![Span::Text(
            EMPTY_PAGE_MESSAGE.to_string(),
        )]));
    }

    let reader_blocks = has_meaningful_blocks(&walker.reader_blocks).then_some(walker.reader_blocks);

    Page {
        url: page_url.clone(),
        title,
        blocks,
        reader_blocks,
        forms: walker.forms,
        snapshot_id: js_snapshot,
    }
}

fn extract_title(document: &Html) -> Option<String> {
    let selector = Selector::parse("title").ok()?;
    let el = document.select(&selector).next()?;
    let raw: String = el.text().collect();
    let collapsed = collapse_whitespace(&sanitize_inline(&raw));
    let trimmed = collapsed.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn extract_base_url(document: &Html, page_url: &Url) -> Url {
    let Ok(selector) = Selector::parse("base[href]") else {
        return page_url.clone();
    };
    for el in document.select(&selector) {
        if let Some(href) = el.value().attr("href")
            && let Some(resolved) = resolve_http_url(page_url, href)
        {
            return resolved;
        }
    }
    page_url.clone()
}

fn collect_labels_by_for(document: &Html) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(selector) = Selector::parse("label[for]") else {
        return map;
    };
    for el in document.select(&selector) {
        if let Some(target_id) = el.value().attr("for") {
            let key = target_id.trim();
            if key.is_empty() {
                continue;
            }
            let raw: String = el.text().collect();
            let text = collapse_whitespace(&sanitize_inline(&raw))
                .trim()
                .to_string();
            if !text.is_empty() {
                map.entry(key.to_string()).or_insert(text);
            }
        }
    }
    map
}

fn find_body(document: &Html) -> Option<ElementRef<'_>> {
    let selector = Selector::parse("body").ok()?;
    document.select(&selector).next()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReaderStrategy {
    MainLandmark,
    ArticleLandmark,
    StripChrome,
}

#[derive(Debug, Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

enum WalkStep<N> {
    Enter(N),
    Exit(ExitAction),
}

enum ExitAction {
    FlushInline,
    TableBlockSpace,
    Heading(u8),
    List,
    ListItem,
    Pre,
    Link,
    Clickable,
    TableRow,
    DataTable,
    NestedTable,
    TableCaption,
    TableHead,
    DataTableRow,
    DataTableCell,
    Form,
    DisabledFieldset,
    TextArea,
    Select,
    OptionItem,
    ButtonSubmit,
    RestoreReaderState(usize, usize),
}

struct ActiveLink {
    url: Option<Url>,
    has_text: bool,
    image_alts: Vec<String>,
}

struct ActiveClickable {
    dom_id: String,
    has_text: bool,
    fallback_label: String,
}

#[derive(Default)]
struct TableRowState {
    has_cell_content: bool,
    pending_sep: bool,
}

struct ActiveTableCell {
    is_header: bool,
    colspan: usize,
}

struct ActiveTableRow {
    cells: Vec<TableCell>,
    used_cols: usize,
    in_thead: bool,
}

struct ActiveTable {
    caption: Option<Vec<Span>>,
    rows: Vec<TableRow>,
    total_cells: usize,
    in_thead: bool,
    in_caption: bool,
    nested_depth: usize,
    current_row: Option<ActiveTableRow>,
    current_cell: Option<ActiveTableCell>,
}

struct SelectCapture {
    form_idx: usize,
    field_idx: usize,
    options: Vec<SelectOption>,
    selected_value: Option<String>,
    current_option: Option<OptionCapture>,
}

struct OptionCapture {
    value_attr: Option<String>,
    selected: bool,
    disabled: bool,
    text: String,
}

struct ButtonCapture {
    form_idx: usize,
    field_idx: usize,
    text: String,
}

struct DomWalker {
    base_url: Url,
    page_url: Url,
    labels_by_for: HashMap<String, String>,
    reader_strategy: ReaderStrategy,
    reader_include_depth: usize,
    reader_exclude_depth: usize,
    blocks: Vec<Block>,
    reader_blocks: Vec<Block>,
    forms: Vec<Form>,
    active_form: Option<usize>,
    implicit_form: Option<usize>,
    js_snapshot: Option<u64>,
    disabled_fieldset_depth: usize,
    textarea_capture: Option<(usize, usize, String)>,
    select_capture: Option<SelectCapture>,
    button_capture: Option<ButtonCapture>,
    inline_buf: Vec<Span>,
    link_stack: Vec<ActiveLink>,
    clickable_stack: Vec<ActiveClickable>,
    list_stack: Vec<ListKind>,
    pending_list_item: Option<(u8, String)>,
    pre_depth: usize,
    pre_buf: String,
    table_row_stack: Vec<TableRowState>,
    active_table: Option<ActiveTable>,
}

impl DomWalker {
    fn new(
        base_url: Url,
        page_url: Url,
        labels_by_for: HashMap<String, String>,
        reader_strategy: ReaderStrategy,
        js_snapshot: Option<u64>,
    ) -> Self {
        let reader_include_depth = usize::from(reader_strategy == ReaderStrategy::StripChrome);
        Self {
            base_url,
            page_url,
            labels_by_for,
            reader_strategy,
            reader_include_depth,
            reader_exclude_depth: 0,
            blocks: Vec::new(),
            reader_blocks: Vec::new(),
            forms: Vec::new(),
            active_form: None,
            implicit_form: None,
            js_snapshot,
            disabled_fieldset_depth: 0,
            textarea_capture: None,
            select_capture: None,
            button_capture: None,
            inline_buf: Vec::new(),
            link_stack: Vec::new(),
            clickable_stack: Vec::new(),
            list_stack: Vec::new(),
            pending_list_item: None,
            pre_depth: 0,
            pre_buf: String::new(),
            table_row_stack: Vec::new(),
            active_table: None,
        }
    }

    fn in_reader_content(&self) -> bool {
        self.reader_include_depth > 0 && self.reader_exclude_depth == 0
    }

    fn push_block(&mut self, block: Block) {
        if self.in_reader_content() {
            self.reader_blocks.push(block.clone());
        }
        self.blocks.push(block);
    }

    fn can_flush_inline_at_reader_boundary(&self) -> bool {
        self.active_table.is_none()
            && self.table_row_stack.is_empty()
            && self.pre_depth == 0
            && self.textarea_capture.is_none()
            && self.select_capture.is_none()
            && self.button_capture.is_none()
    }

    /// Strictly iterative DFS over the DOM tree so arbitrarily deep nesting cannot overflow the stack.
    fn walk(&mut self, root: ElementRef<'_>) {
        let root_id = root.id();
        let mut stack = vec![WalkStep::Enter(*root)];

        while let Some(step) = stack.pop() {
            match step {
                WalkStep::Enter(node_ref) => match node_ref.value() {
                    Node::Text(text) => self.push_text(text),
                    Node::Element(el) => {
                        let tag = el.name().to_ascii_lowercase();
                        if should_skip_element(&tag, el) {
                            continue;
                        }

                        let is_root = node_ref.id() == root_id;
                        let enters_include =
                            !is_root && is_reader_include(&tag, el, self.reader_strategy);
                        let enters_exclude = !is_root
                            && !enters_include
                            && (is_reader_exclude(&tag, el, self.reader_strategy)
                                || (matches!(tag.as_str(), "ul" | "ol")
                                    && ElementRef::wrap(node_ref)
                                        .is_some_and(is_language_link_list)));

                        if enters_include || enters_exclude {
                            if self.can_flush_inline_at_reader_boundary() {
                                self.flush_inline_as_default();
                            }
                            let prev_inc = self.reader_include_depth;
                            let prev_exc = self.reader_exclude_depth;
                            if enters_include {
                                self.reader_include_depth += 1;
                            }
                            if enters_exclude {
                                self.reader_exclude_depth += 1;
                            }
                            // Push reader restore before element's ExitAction so element's own
                            // ExitAction flushes while still inside this element's reader scope.
                            stack.push(WalkStep::Exit(ExitAction::RestoreReaderState(
                                prev_inc, prev_exc,
                            )));
                        }

                        if let Some(action) = self.enter_element(&tag, el, ElementRef::wrap(node_ref))
                        {
                            stack.push(WalkStep::Exit(action));
                        }

                        if self.js_snapshot.is_some()
                            && self.select_capture.is_none()
                            && self.textarea_capture.is_none()
                            && self.button_capture.is_none()
                            && el.attr("data-termweb-clickable") == Some("1")
                            && let Some(dom_id) = el.attr("data-termweb-id").filter(|s| !s.is_empty())
                        {
                            let fallback_label = el
                                .attr("aria-label")
                                .or_else(|| el.attr("title"))
                                .map(|s| collapse_whitespace(&sanitize_inline(s)).trim().to_string())
                                .unwrap_or_default();
                            self.clickable_stack.push(ActiveClickable {
                                dom_id: dom_id.to_string(),
                                has_text: false,
                                fallback_label,
                            });
                            stack.push(WalkStep::Exit(ExitAction::Clickable));
                        }

                        // Push children in reverse so leftmost child is processed first.
                        let children: Vec<_> = node_ref.children().collect();
                        for child in children.into_iter().rev() {
                            stack.push(WalkStep::Enter(child));
                        }
                    }
                    _ => {}
                },
                WalkStep::Exit(action) => self.exit_element(action),
            }
        }

        self.flush_inline_as_default();
    }

    fn resolve_field_label(&self, el: &scraper::node::Element, fallback_name: &str) -> String {
        if let Some(id) = el.attr("id")
            && let Some(label) = self.labels_by_for.get(id.trim())
        {
            return label.clone();
        }
        for attr in ["aria-label", "placeholder", "title"] {
            if let Some(raw) = el.attr(attr) {
                let clean = sanitize_inline(raw).trim().to_string();
                if !clean.is_empty() {
                    return clean;
                }
            }
        }
        sanitize_inline(fallback_name).trim().to_string()
    }

    fn is_disabled(&self, el: &scraper::node::Element) -> bool {
        self.disabled_fieldset_depth > 0 || el.attr("disabled").is_some()
    }

    fn dom_id_attr(&self, el: &scraper::node::Element) -> Option<String> {
        self.js_snapshot?;
        el.attr("data-termweb-id")
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    fn ensure_control_form(&mut self) -> Option<usize> {
        if let Some(idx) = self.active_form {
            return Some(idx);
        }
        self.js_snapshot?;
        if let Some(idx) = self.implicit_form {
            return Some(idx);
        }
        let idx = self.forms.len();
        self.forms.push(Form {
            method: FormMethod::Get,
            action: self.page_url.clone(),
            enctype: FormEnctype::UrlEncoded,
            fields: Vec::new(),
            is_implicit: true,
        });
        self.implicit_form = Some(idx);
        Some(idx)
    }

    fn push_form_field(&mut self, form_idx: usize, field: Field, visible: bool) -> usize {
        let field_idx = self.forms[form_idx].fields.len();
        self.forms[form_idx].fields.push(field);
        if visible {
            self.flush_inline_as_default();
            self.push_block(Block::Field {
                form: form_idx,
                field: field_idx,
            });
        }
        field_idx
    }

    fn enter_element(
        &mut self,
        tag: &str,
        el: &scraper::node::Element,
        el_ref: Option<ElementRef<'_>>,
    ) -> Option<ExitAction> {
        // Inside <select>, only handle <option>.
        if let Some(ref mut sel) = self.select_capture {
            if tag == "option" {
                sel.current_option = Some(OptionCapture {
                    value_attr: el.attr("value").map(sanitize_inline),
                    selected: el.attr("selected").is_some(),
                    disabled: el.attr("disabled").is_some(),
                    text: String::new(),
                });
                return Some(ExitAction::OptionItem);
            }
            return None;
        }

        // Inside <textarea> or <button type="submit">, ignore inner tags (capture text only).
        if self.textarea_capture.is_some() || self.button_capture.is_some() {
            return None;
        }

        // Inside a structured data table, handle table tags and keep inner block elements inline.
        if self.active_table.is_some() {
            return self.enter_data_table_element(tag, el);
        }

        if tag == "table"
            && el_ref.is_some_and(is_data_table)
        {
            self.flush_inline_as_default();
            self.active_table = Some(ActiveTable {
                caption: None,
                rows: Vec::new(),
                total_cells: 0,
                in_thead: false,
                in_caption: false,
                nested_depth: 0,
                current_row: None,
                current_cell: None,
            });
            return Some(ExitAction::DataTable);
        }

        match tag {
            "form" => {
                if self.table_row_stack.is_empty() {
                    self.flush_inline_as_default();
                } else {
                    self.push_inline_space();
                }
                if self.active_form.is_none() {
                    let action = match el.attr("action").map(str::trim) {
                        Some(raw) if !raw.is_empty() => resolve_http_url(&self.base_url, raw)
                            .or_else(|| self.js_snapshot.map(|_| self.page_url.clone())),
                        _ => Some(self.page_url.clone()),
                    };
                    if let Some(action) = action {
                        let method = match el.attr("method").map(|m| m.trim().to_ascii_lowercase())
                        {
                            Some(ref m) if m == "post" => FormMethod::Post,
                            _ => FormMethod::Get,
                        };
                        let enctype = match el
                            .attr("enctype")
                            .map(|e| e.trim().to_ascii_lowercase())
                        {
                            Some(ref e) if e == "multipart/form-data" => FormEnctype::Multipart,
                            Some(ref e) if e == "text/plain" => FormEnctype::TextPlain,
                            _ => FormEnctype::UrlEncoded,
                        };
                        let form_idx = self.forms.len();
                        self.forms.push(Form {
                            method,
                            action,
                            enctype,
                            fields: Vec::new(),
                            is_implicit: false,
                        });
                        self.active_form = Some(form_idx);
                        return Some(ExitAction::Form);
                    }
                }
                if self.table_row_stack.is_empty() {
                    Some(ExitAction::FlushInline)
                } else {
                    Some(ExitAction::TableBlockSpace)
                }
            }
            "fieldset" => {
                if el.attr("disabled").is_some() {
                    self.disabled_fieldset_depth += 1;
                    Some(ExitAction::DisabledFieldset)
                } else {
                    None
                }
            }
            "input" => {
                let form_idx = self.ensure_control_form()?;
                let input_type = el
                    .attr("type")
                    .map(|t| t.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "text".to_string());
                let name = el
                    .attr("name")
                    .map(|s| sanitize_inline(s).trim().to_string())
                    .unwrap_or_default();
                let disabled = self.is_disabled(el);
                let dom_id = self.dom_id_attr(el);

                match input_type.as_str() {
                    "button" | "reset" => {
                        self.js_snapshot?;
                        let value = el.attr("value").map(sanitize_inline).unwrap_or_default();
                        let label = if !value.trim().is_empty() {
                            value.trim().to_string()
                        } else {
                            let resolved = self.resolve_field_label(el, &name);
                            if !resolved.is_empty() {
                                resolved
                            } else if input_type == "reset" {
                                "Reset".to_string()
                            } else {
                                "Przycisk".to_string()
                            }
                        };
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label,
                                value,
                                kind: FieldKind::Button,
                                disabled,
                                dom_id,
                                password_len: None,
                            },
                            true,
                        );
                        None
                    }
                    "hidden" => {
                        let value = el.attr("value").map(sanitize_inline).unwrap_or_default();
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label: String::new(),
                                value,
                                kind: FieldKind::Hidden,
                                disabled,
                                dom_id,
                                password_len: None,
                            },
                            false,
                        );
                        None
                    }
                    "password" => {
                        let label = self.resolve_field_label(el, &name);
                        let (value, password_len) = if self.js_snapshot.is_some() {
                            let len = el
                                .attr("data-termweb-pw-len")
                                .and_then(|s| s.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            (String::new(), Some(len))
                        } else {
                            (el.attr("value").map(sanitize_inline).unwrap_or_default(), None)
                        };
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label,
                                value,
                                kind: FieldKind::Password,
                                disabled,
                                dom_id,
                                password_len,
                            },
                            true,
                        );
                        None
                    }
                    "checkbox" => {
                        let label = self.resolve_field_label(el, &name);
                        let value = el
                            .attr("value")
                            .map(sanitize_inline)
                            .unwrap_or_else(|| "on".to_string());
                        let checked = el.attr("checked").is_some();
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label,
                                value,
                                kind: FieldKind::Checkbox { checked },
                                disabled,
                                dom_id,
                                password_len: None,
                            },
                            true,
                        );
                        None
                    }
                    "radio" => {
                        let label = self.resolve_field_label(el, &name);
                        let value = el
                            .attr("value")
                            .map(sanitize_inline)
                            .unwrap_or_else(|| "on".to_string());
                        let checked = el.attr("checked").is_some();
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label,
                                value,
                                kind: FieldKind::Radio { checked },
                                disabled,
                                dom_id,
                                password_len: None,
                            },
                            true,
                        );
                        None
                    }
                    "submit" | "image" => {
                        let value = el.attr("value").map(sanitize_inline).unwrap_or_default();
                        let label = if !value.trim().is_empty() {
                            value.trim().to_string()
                        } else if let Some(alt) = el.attr("alt") {
                            let clean = sanitize_inline(alt).trim().to_string();
                            if clean.is_empty() {
                                "Wyślij".to_string()
                            } else {
                                clean
                            }
                        } else {
                            "Wyślij".to_string()
                        };
                        let kind = if self.active_form.is_some() {
                            FieldKind::Submit
                        } else {
                            FieldKind::Button
                        };
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label,
                                value,
                                kind,
                                disabled,
                                dom_id,
                                password_len: None,
                            },
                            true,
                        );
                        None
                    }
                    "file" => {
                        let label = self.resolve_field_label(el, &name);
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label,
                                value: String::new(),
                                kind: FieldKind::File,
                                disabled,
                                dom_id,
                                password_len: None,
                            },
                            true,
                        );
                        None
                    }
                    _ => {
                        let label = self.resolve_field_label(el, &name);
                        let value = el.attr("value").map(sanitize_inline).unwrap_or_default();
                        self.push_form_field(
                            form_idx,
                            Field {
                                name,
                                label,
                                value,
                                kind: FieldKind::Text,
                                disabled,
                                dom_id,
                                password_len: None,
                            },
                            true,
                        );
                        None
                    }
                }
            }
            "textarea" => {
                let form_idx = self.ensure_control_form()?;
                let name = el
                    .attr("name")
                    .map(|s| sanitize_inline(s).trim().to_string())
                    .unwrap_or_default();
                let label = self.resolve_field_label(el, &name);
                let disabled = self.is_disabled(el);
                let dom_id = self.dom_id_attr(el);
                let field_idx = self.push_form_field(
                    form_idx,
                    Field {
                        name,
                        label,
                        value: String::new(),
                        kind: FieldKind::TextArea,
                        disabled,
                        dom_id,
                        password_len: None,
                    },
                    true,
                );
                self.textarea_capture = Some((form_idx, field_idx, String::new()));
                Some(ExitAction::TextArea)
            }
            "select" => {
                let form_idx = self.ensure_control_form()?;
                let name = el
                    .attr("name")
                    .map(|s| sanitize_inline(s).trim().to_string())
                    .unwrap_or_default();
                let label = self.resolve_field_label(el, &name);
                let disabled = self.is_disabled(el);
                let dom_id = self.dom_id_attr(el);
                let field_idx = self.push_form_field(
                    form_idx,
                    Field {
                        name,
                        label,
                        value: String::new(),
                        kind: FieldKind::Select {
                            options: Vec::new(),
                        },
                        disabled,
                        dom_id,
                        password_len: None,
                    },
                    true,
                );
                self.select_capture = Some(SelectCapture {
                    form_idx,
                    field_idx,
                    options: Vec::new(),
                    selected_value: None,
                    current_option: None,
                });
                Some(ExitAction::Select)
            }
            "button" => {
                let form_idx = self.ensure_control_form()?;
                let btn_type = el
                    .attr("type")
                    .map(|t| t.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "submit".to_string());
                let is_submit = btn_type == "submit" && self.active_form.is_some();
                if !is_submit && self.js_snapshot.is_none() {
                    return None;
                }
                let name = el
                    .attr("name")
                    .map(|s| sanitize_inline(s).trim().to_string())
                    .unwrap_or_default();
                let value = el.attr("value").map(sanitize_inline).unwrap_or_default();
                let disabled = self.is_disabled(el);
                let dom_id = self.dom_id_attr(el);
                let fallback_label = el
                    .attr("aria-label")
                    .or_else(|| el.attr("title"))
                    .map(|s| collapse_whitespace(&sanitize_inline(s)).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if is_submit {
                            "Wyślij".to_string()
                        } else {
                            "Przycisk".to_string()
                        }
                    });
                let field_idx = self.push_form_field(
                    form_idx,
                    Field {
                        name,
                        label: fallback_label,
                        value,
                        kind: if is_submit {
                            FieldKind::Submit
                        } else {
                            FieldKind::Button
                        },
                        disabled,
                        dom_id,
                        password_len: None,
                    },
                    true,
                );
                self.button_capture = Some(ButtonCapture {
                    form_idx,
                    field_idx,
                    text: String::new(),
                });
                Some(ExitAction::ButtonSubmit)
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush_inline_as_default();
                let level = tag.as_bytes()[1] - b'0';
                Some(ExitAction::Heading(level))
            }
            "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav"
            | "aside" | "blockquote" | "figcaption" | "dt" | "dd" | "address" => {
                if self.table_row_stack.is_empty() {
                    self.flush_inline_as_default();
                    Some(ExitAction::FlushInline)
                } else {
                    self.push_inline_space();
                    Some(ExitAction::TableBlockSpace)
                }
            }
            "ul" => {
                self.flush_inline_as_default();
                self.list_stack.push(ListKind::Unordered);
                Some(ExitAction::List)
            }
            "ol" => {
                self.flush_inline_as_default();
                let start = el
                    .attr("start")
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .unwrap_or(1);
                self.list_stack.push(ListKind::Ordered(start));
                Some(ExitAction::List)
            }
            "li" => {
                self.flush_inline_as_default();
                let depth = self.list_stack.len().saturating_sub(1) as u8;
                let marker = match self.list_stack.last_mut() {
                    Some(ListKind::Ordered(next)) => {
                        let current = *next;
                        *next = next.saturating_add(1);
                        format!("{current}.")
                    }
                    _ => "•".to_string(),
                };
                self.pending_list_item = Some((depth, marker));
                Some(ExitAction::ListItem)
            }
            "pre" => {
                self.flush_inline_as_default();
                self.pre_depth += 1;
                Some(ExitAction::Pre)
            }
            "br" => {
                if self.pre_depth > 0 {
                    self.pre_buf.push('\n');
                } else if self.table_row_stack.is_empty() {
                    self.flush_inline_as_default();
                } else {
                    self.push_inline_space();
                }
                None
            }
            "hr" => {
                self.flush_inline_as_default();
                self.push_block(Block::Rule);
                None
            }
            "img" => {
                if let Some(src) = el.attr("src")
                    && let Some(url) = resolve_http_url(&self.base_url, src)
                {
                    self.flush_inline_as_default();
                    let alt = el
                        .attr("alt")
                        .map(sanitize_inline)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if let Some(active) = self.link_stack.iter_mut().rev().find(|l| l.url.is_some())
                    {
                        active.image_alts.push(alt.clone());
                    }
                    self.push_block(Block::Image { alt, url });
                } else if let Some(alt) = el.attr("alt") {
                    let clean = sanitize_inline(alt);
                    if !clean.trim().is_empty() {
                        self.push_inline_text(&clean);
                    }
                }
                None
            }
            "a" => {
                let url = if self.js_snapshot.is_some()
                    && el.attr("data-termweb-clickable") == Some("1")
                {
                    None
                } else {
                    el.attr("href")
                        .and_then(|href| resolve_http_url(&self.base_url, href))
                };
                self.link_stack.push(ActiveLink {
                    url,
                    has_text: false,
                    image_alts: Vec::new(),
                });
                Some(ExitAction::Link)
            }
            "tr" => {
                self.flush_inline_as_default();
                self.table_row_stack.push(TableRowState::default());
                Some(ExitAction::TableRow)
            }
            "td" | "th" => {
                if let Some(row) = self.table_row_stack.last_mut()
                    && row.has_cell_content
                {
                    row.pending_sep = true;
                }
                None
            }
            _ => None,
        }
    }

    fn enter_data_table_element(
        &mut self,
        tag: &str,
        el: &scraper::node::Element,
    ) -> Option<ExitAction> {
        let tbl = self.active_table.as_mut()?;

        if tag == "table" {
            tbl.nested_depth += 1;
            return Some(ExitAction::NestedTable);
        }

        if tbl.nested_depth == 0 {
            match tag {
                "caption" => {
                    if tbl.caption.is_none() && tbl.current_cell.is_none() && !tbl.in_caption {
                        self.inline_buf.clear();
                        tbl.in_caption = true;
                        return Some(ExitAction::TableCaption);
                    }
                    return None;
                }
                "thead" => {
                    tbl.in_thead = true;
                    return Some(ExitAction::TableHead);
                }
                "tr" => {
                    if tbl.current_row.is_none()
                        && tbl.rows.len() < MAX_TABLE_ROWS
                        && tbl.total_cells < MAX_TABLE_CELLS
                    {
                        tbl.current_row = Some(ActiveTableRow {
                            cells: Vec::new(),
                            used_cols: 0,
                            in_thead: tbl.in_thead,
                        });
                        return Some(ExitAction::DataTableRow);
                    }
                    return None;
                }
                "td" | "th" => {
                    let can_add = tbl.total_cells < MAX_TABLE_CELLS
                        && tbl.current_cell.is_none()
                        && tbl
                            .current_row
                            .as_ref()
                            .is_some_and(|r| r.used_cols < MAX_TABLE_COLS);
                    if can_add {
                        let used = tbl.current_row.as_ref().map_or(0, |r| r.used_cols);
                        let colspan = parse_colspan(el).min(MAX_TABLE_COLS - used);
                        self.inline_buf.clear();
                        tbl.current_cell = Some(ActiveTableCell {
                            is_header: tag == "th",
                            colspan,
                        });
                        return Some(ExitAction::DataTableCell);
                    }
                    return None;
                }
                _ => {}
            }
        } else if matches!(tag, "tr" | "td" | "th") {
            self.push_inline_space();
            return Some(ExitAction::TableBlockSpace);
        }

        // Only process inline/cell content when actually inside a cell or caption.
        if tbl.current_cell.is_none() && !tbl.in_caption {
            return None;
        }

        match tag {
            "a" => {
                let url = if self.js_snapshot.is_some()
                    && el.attr("data-termweb-clickable") == Some("1")
                {
                    None
                } else {
                    el.attr("href")
                        .and_then(|href| resolve_http_url(&self.base_url, href))
                };
                self.link_stack.push(ActiveLink {
                    url,
                    has_text: false,
                    image_alts: Vec::new(),
                });
                Some(ExitAction::Link)
            }
            "img" => {
                let alt = el
                    .attr("alt")
                    .map(sanitize_inline)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if let Some(active) = self.link_stack.iter_mut().rev().find(|l| l.url.is_some()) {
                    active.image_alts.push(alt);
                } else if !alt.is_empty() {
                    self.push_inline_space();
                    self.push_inline_text(&format!("[obraz: {alt}]"));
                    self.push_inline_space();
                }
                None
            }
            "br" | "hr" => {
                self.push_inline_space();
                None
            }
            "li" => {
                if !self.inline_buf.is_empty() {
                    self.push_separator(" • ");
                }
                Some(ExitAction::TableBlockSpace)
            }
            "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav"
            | "aside" | "blockquote" | "figcaption" | "dt" | "dd" | "address" | "h1" | "h2"
            | "h3" | "h4" | "h5" | "h6" | "ul" | "ol" | "pre" | "form" => {
                self.push_inline_space();
                Some(ExitAction::TableBlockSpace)
            }
            _ => None,
        }
    }

    fn exit_element(&mut self, action: ExitAction) {
        match action {
            ExitAction::FlushInline => self.flush_inline_as_default(),
            ExitAction::TableBlockSpace => self.push_inline_space(),
            ExitAction::Form => {
                if self.table_row_stack.is_empty() {
                    self.flush_inline_as_default();
                } else {
                    self.push_inline_space();
                }
                self.active_form = None;
            }
            ExitAction::DisabledFieldset => {
                self.disabled_fieldset_depth = self.disabled_fieldset_depth.saturating_sub(1);
            }
            ExitAction::TextArea => {
                if let Some((form_idx, field_idx, raw)) = self.textarea_capture.take() {
                    self.forms[form_idx].fields[field_idx].value = sanitize_text(&raw);
                }
            }
            ExitAction::OptionItem => {
                if let Some(ref mut sel) = self.select_capture
                    && let Some(opt) = sel.current_option.take()
                {
                    let label = collapse_whitespace(&sanitize_inline(&opt.text))
                        .trim()
                        .to_string();
                    let value = opt.value_attr.unwrap_or_else(|| label.clone());
                    if !opt.disabled && (opt.selected || sel.selected_value.is_none()) {
                        sel.selected_value = Some(value.clone());
                    }
                    sel.options.push(SelectOption { value, label });
                }
            }
            ExitAction::Select => {
                if let Some(sel) = self.select_capture.take() {
                    let field = &mut self.forms[sel.form_idx].fields[sel.field_idx];
                    field.value = sel.selected_value.unwrap_or_default();
                    field.kind = FieldKind::Select {
                        options: sel.options,
                    };
                }
            }
            ExitAction::ButtonSubmit => {
                if let Some(btn) = self.button_capture.take() {
                    let label = collapse_whitespace(&sanitize_inline(&btn.text))
                        .trim()
                        .to_string();
                    if !label.is_empty() {
                        self.forms[btn.form_idx].fields[btn.field_idx].label = label;
                    }
                }
            }
            ExitAction::Heading(level) => {
                let spans = self.take_trimmed_spans();
                if !spans.is_empty() {
                    self.push_block(Block::Heading { level, spans });
                }
            }
            ExitAction::List => {
                self.flush_inline_as_default();
                self.list_stack.pop();
            }
            ExitAction::ListItem => {
                self.flush_inline_as_default();
                self.pending_list_item = None;
            }
            ExitAction::Pre => {
                self.pre_depth = self.pre_depth.saturating_sub(1);
                if self.pre_depth == 0 {
                    let text = sanitize_text(&std::mem::take(&mut self.pre_buf));
                    if !text.trim().is_empty() {
                        self.push_block(Block::Preformatted(text));
                    }
                }
            }
            ExitAction::Link => {
                if let Some(link) = self.link_stack.pop()
                    && let Some(url) = link.url
                    && !link.has_text
                    && !link.image_alts.is_empty()
                    && self.in_capturable_inline_context()
                {
                    let label = link
                        .image_alts
                        .into_iter()
                        .find(|a| !a.is_empty())
                        .unwrap_or_else(|| "link".to_string());
                    self.flush_pending_table_sep();
                    self.inline_buf.push(Span::Link { text: label, url });
                    if let Some(row) = self.table_row_stack.last_mut() {
                        row.has_cell_content = true;
                    }
                }
            }
            ExitAction::Clickable => {
                if let Some(clickable) = self.clickable_stack.pop()
                    && !clickable.has_text
                    && !clickable.fallback_label.is_empty()
                    && self.in_capturable_inline_context()
                {
                    self.flush_pending_table_sep();
                    self.inline_buf.push(Span::Clickable {
                        text: clickable.fallback_label,
                        dom_id: clickable.dom_id,
                    });
                    if let Some(row) = self.table_row_stack.last_mut() {
                        row.has_cell_content = true;
                    }
                }
            }
            ExitAction::TableRow => {
                self.table_row_stack.pop();
                let spans = self.take_trimmed_spans();
                if !spans.is_empty() {
                    self.push_block(Block::Paragraph(spans));
                }
            }
            ExitAction::NestedTable => {
                if let Some(ref mut tbl) = self.active_table {
                    tbl.nested_depth = tbl.nested_depth.saturating_sub(1);
                }
            }
            ExitAction::TableCaption => {
                let spans = self.take_trimmed_spans();
                if let Some(ref mut tbl) = self.active_table {
                    tbl.in_caption = false;
                    if !spans.is_empty() && tbl.caption.is_none() {
                        tbl.caption = Some(spans);
                    }
                }
            }
            ExitAction::TableHead => {
                if let Some(ref mut tbl) = self.active_table {
                    tbl.in_thead = false;
                }
            }
            ExitAction::DataTableCell => {
                let spans = self.take_trimmed_spans();
                if let Some(ref mut tbl) = self.active_table
                    && let Some(cell) = tbl.current_cell.take()
                    && let Some(ref mut row) = tbl.current_row
                {
                    row.used_cols += cell.colspan;
                    tbl.total_cells += 1;
                    row.cells.push(TableCell {
                        spans,
                        is_header: cell.is_header,
                        colspan: cell.colspan,
                    });
                }
            }
            ExitAction::DataTableRow => {
                if let Some(ref mut tbl) = self.active_table
                    && let Some(row) = tbl.current_row.take()
                    && row.cells.iter().any(|c| !c.spans.is_empty())
                {
                    let is_header = row.in_thead
                        || row
                            .cells
                            .iter()
                            .filter(|c| !c.spans.is_empty())
                            .all(|c| c.is_header);
                    tbl.rows.push(TableRow {
                        cells: row.cells,
                        is_header,
                    });
                }
            }
            ExitAction::DataTable => {
                if let Some(tbl) = self.active_table.take()
                    && (!tbl.rows.is_empty() || tbl.caption.is_some())
                {
                    self.push_block(Block::Table(Table {
                        caption: tbl.caption,
                        rows: tbl.rows,
                    }));
                }
            }
            ExitAction::RestoreReaderState(prev_inc, prev_exc) => {
                if self.can_flush_inline_at_reader_boundary() {
                    self.flush_inline_as_default();
                }
                self.reader_include_depth = prev_inc;
                self.reader_exclude_depth = prev_exc;
            }
        }
    }

    fn push_text(&mut self, raw: &str) {
        if let Some((_, _, ref mut buf)) = self.textarea_capture {
            buf.push_str(raw);
            return;
        }
        if let Some(ref mut sel) = self.select_capture {
            if let Some(ref mut opt) = sel.current_option {
                opt.text.push_str(raw);
            }
            return;
        }
        if let Some(ref mut btn) = self.button_capture {
            btn.text.push_str(raw);
            return;
        }
        if self.pre_depth > 0 {
            self.pre_buf.push_str(raw);
            return;
        }
        let clean = sanitize_inline(raw);
        let collapsed = collapse_whitespace(&clean);
        self.push_inline_text(&collapsed);
    }

    fn has_pending_table_sep(&self) -> bool {
        self.table_row_stack.last().is_some_and(|r| r.pending_sep)
    }

    fn flush_pending_table_sep(&mut self) {
        if let Some(row) = self.table_row_stack.last_mut()
            && row.pending_sep
        {
            row.pending_sep = false;
            if !self.inline_buf.is_empty() {
                self.push_separator(" | ");
            }
        }
    }

    fn push_inline_space(&mut self) {
        if self.inline_buf.is_empty() || self.ends_with_space() || self.has_pending_table_sep() {
            return;
        }
        if let Some(Span::Text(existing)) = self.inline_buf.last_mut() {
            existing.push(' ');
        } else {
            self.inline_buf.push(Span::Text(" ".to_string()));
        }
    }

    fn in_capturable_inline_context(&self) -> bool {
        match &self.active_table {
            Some(tbl) => tbl.current_cell.is_some() || tbl.in_caption,
            None => true,
        }
    }

    fn push_inline_text(&mut self, text: &str) {
        if text.is_empty() || !self.in_capturable_inline_context() {
            return;
        }

        let has_non_space = !text.trim().is_empty();
        if !has_non_space && self.has_pending_table_sep() {
            // Do not let whitespace-only table cells trigger a column separator.
            return;
        }

        if has_non_space {
            self.flush_pending_table_sep();
        }

        // Avoid leading whitespace at the beginning of a block or double spaces across spans.
        let text = if self.inline_buf.is_empty() {
            text.trim_start()
        } else if self.ends_with_space() && text.starts_with(' ') {
            &text[1..]
        } else {
            text
        };

        if text.is_empty() {
            return;
        }

        if has_non_space {
            if let Some(row) = self.table_row_stack.last_mut() {
                row.has_cell_content = true;
            }
            if let Some(active) = self.link_stack.iter_mut().rev().find(|l| l.url.is_some()) {
                active.has_text = true;
            } else if let Some(active) = self.clickable_stack.last_mut() {
                active.has_text = true;
            }
        }

        let active_link = self
            .link_stack
            .iter()
            .rev()
            .find_map(|l| l.url.as_ref())
            .cloned();
        match active_link {
            Some(url) => {
                if let Some(Span::Link {
                    text: existing,
                    url: existing_url,
                }) = self.inline_buf.last_mut()
                    && existing_url == &url
                {
                    existing.push_str(text);
                    return;
                }
                self.inline_buf.push(Span::Link {
                    text: text.to_string(),
                    url,
                });
            }
            None => {
                if let Some(dom_id) = self.clickable_stack.last().map(|c| c.dom_id.clone()) {
                    if let Some(Span::Clickable {
                        text: existing,
                        dom_id: existing_id,
                    }) = self.inline_buf.last_mut()
                        && existing_id == &dom_id
                    {
                        existing.push_str(text);
                        return;
                    }
                    self.inline_buf.push(Span::Clickable {
                        text: text.to_string(),
                        dom_id,
                    });
                    return;
                }
                if let Some(Span::Text(existing)) = self.inline_buf.last_mut() {
                    existing.push_str(text);
                    return;
                }
                self.inline_buf.push(Span::Text(text.to_string()));
            }
        }
    }

    fn push_separator(&mut self, sep: &str) {
        self.trim_trailing_space();
        if let Some(Span::Text(existing)) = self.inline_buf.last_mut() {
            existing.push_str(sep);
        } else {
            self.inline_buf.push(Span::Text(sep.to_string()));
        }
    }

    fn ends_with_space(&self) -> bool {
        match self.inline_buf.last() {
            Some(Span::Text(t))
            | Some(Span::Link { text: t, .. })
            | Some(Span::Clickable { text: t, .. }) => t.ends_with(' '),
            None => false,
        }
    }

    fn trim_trailing_space(&mut self) {
        while let Some(last) = self.inline_buf.last_mut() {
            let text = match last {
                Span::Text(t)
                | Span::Link { text: t, .. }
                | Span::Clickable { text: t, .. } => t,
            };
            let trimmed_len = text.trim_end().len();
            text.truncate(trimmed_len);
            if text.is_empty() {
                self.inline_buf.pop();
            } else {
                break;
            }
        }
    }

    fn take_trimmed_spans(&mut self) -> Vec<Span> {
        self.trim_trailing_space();
        if let Some(row) = self.table_row_stack.last_mut() {
            row.has_cell_content = false;
            row.pending_sep = false;
        }
        std::mem::take(&mut self.inline_buf)
    }

    fn flush_inline_as_default(&mut self) {
        let spans = self.take_trimmed_spans();
        if spans.is_empty() {
            return;
        }
        if let Some((depth, marker)) = self.pending_list_item.take() {
            self.push_block(Block::ListItem {
                depth,
                marker,
                spans,
            });
        } else {
            self.push_block(Block::Paragraph(spans));
        }
    }
}

fn detect_reader_strategy(root: ElementRef<'_>) -> ReaderStrategy {
    let root_id = root.id();
    let mut stack = vec![*root];
    let mut has_article = false;

    while let Some(node_ref) = stack.pop() {
        if let Node::Element(el) = node_ref.value() {
            let tag = el.name().to_ascii_lowercase();
            if should_skip_element(&tag, el) {
                continue;
            }
            if node_ref.id() != root_id {
                if tag == "main" || has_aria_role(el, "main") {
                    return ReaderStrategy::MainLandmark;
                }
                if tag == "article" {
                    has_article = true;
                }
            }
            for child in node_ref.children() {
                stack.push(child);
            }
        }
    }

    if has_article {
        ReaderStrategy::ArticleLandmark
    } else {
        ReaderStrategy::StripChrome
    }
}

fn is_reader_include(tag: &str, el: &scraper::node::Element, strategy: ReaderStrategy) -> bool {
    match strategy {
        ReaderStrategy::MainLandmark => tag == "main" || has_aria_role(el, "main"),
        ReaderStrategy::ArticleLandmark => tag == "article",
        ReaderStrategy::StripChrome => false,
    }
}

fn is_reader_exclude(tag: &str, el: &scraper::node::Element, strategy: ReaderStrategy) -> bool {
    match strategy {
        ReaderStrategy::MainLandmark | ReaderStrategy::ArticleLandmark => {
            if matches!(tag, "nav" | "aside" | "menu") {
                return true;
            }
            if has_any_aria_role(el, &["navigation", "complementary", "menu", "menubar"]) {
                return true;
            }
            is_menu_container_tag(tag) && has_typical_menu_hint(el)
        }
        ReaderStrategy::StripChrome => {
            if matches!(tag, "nav" | "aside" | "header" | "footer" | "menu") {
                return true;
            }
            if has_any_aria_role(
                el,
                &[
                    "navigation",
                    "banner",
                    "contentinfo",
                    "complementary",
                    "menu",
                    "menubar",
                ],
            ) {
                return true;
            }
            is_menu_container_tag(tag) && has_typical_menu_hint(el)
        }
    }
}

fn is_menu_container_tag(tag: &str) -> bool {
    matches!(tag, "div" | "section" | "ul" | "ol")
}

fn has_aria_role(el: &scraper::node::Element, expected: &str) -> bool {
    el.attr("role").is_some_and(|raw| {
        raw.split_whitespace()
            .any(|token| token.eq_ignore_ascii_case(expected))
    })
}

fn has_any_aria_role(el: &scraper::node::Element, roles: &[&str]) -> bool {
    el.attr("role").is_some_and(|raw| {
        raw.split_whitespace()
            .any(|token| roles.iter().any(|r| token.eq_ignore_ascii_case(r)))
    })
}

fn has_typical_menu_hint(el: &scraper::node::Element) -> bool {
    const MENU_TOKENS: &[&str] = &[
        "nav",
        "navbar",
        "navigation",
        "menu",
        "menubar",
        "main-menu",
        "top-menu",
        "nav-menu",
        "site-nav",
        "sidebar",
        "side-bar",
        "breadcrumb",
        "breadcrumbs",
        "toc",
        "table-of-contents",
        "site-header",
        "site-footer",
        "cookie-banner",
        "cookie-notice",
        "p-lang",
        "p-lang-btn",
        "mw-portlet-lang",
        "interlanguage-link",
        "vector-dropdown",
        "vector-dropdown-content",
        "vector-menu-content",
        "vector-menu-content-list",
        "vector-page-toolbar",
        "lang-list",
        "language-list",
        "language-switcher",
        "lang-switcher",
        "lang-menu",
        "language-menu",
    ];

    if let Some(id) = el.attr("id") {
        let trimmed = id.trim();
        if MENU_TOKENS.iter().any(|t| trimmed.eq_ignore_ascii_case(t)) {
            return true;
        }
    }
    if let Some(class) = el.attr("class")
        && class
            .split_whitespace()
            .any(|token| MENU_TOKENS.iter().any(|t| token.eq_ignore_ascii_case(t)))
    {
        return true;
    }
    false
}

/// Detects `<ul>`/`<ol>` language switcher lists (e.g. Wikipedia interlanguage lists)
/// where at least 3 links exist and at least 80% carry `hreflang` or `lang`.
fn is_language_link_list(list_el: ElementRef<'_>) -> bool {
    let mut total_links = 0usize;
    let mut lang_links = 0usize;
    let mut stack: Vec<_> = list_el.children().collect();

    while let Some(node) = stack.pop() {
        if let Node::Element(el) = node.value() {
            let tag = el.name();
            if tag.eq_ignore_ascii_case("a") {
                total_links += 1;
                if el.attr("hreflang").is_some()
                    || (el.attr("lang").is_some() && el.attr("href").is_some())
                {
                    lang_links += 1;
                }
                continue;
            }
            if tag.eq_ignore_ascii_case("script") || tag.eq_ignore_ascii_case("style") {
                continue;
            }
            for child in node.children() {
                stack.push(child);
            }
        }
    }

    total_links >= 3 && lang_links * 5 >= total_links * 4
}

fn has_meaningful_blocks(blocks: &[Block]) -> bool {
    blocks.iter().any(|b| !matches!(b, Block::Rule))
}

fn parse_colspan(el: &scraper::node::Element) -> usize {
    el.attr("colspan")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1)
        .min(MAX_TABLE_COLS)
}

/// Classifies whether an HTML `<table>` is a structured data table vs. a page-layout table.
///
/// Uses a bounded iterative scan so hostile or deeply nested tables cannot hang parsing.
fn is_data_table(table_el: ElementRef<'_>) -> bool {
    let el = table_el.value();
    if has_any_aria_role(el, &["presentation", "none"]) {
        return false;
    }
    let border_zero = el.attr("border").is_some_and(|b| b.trim() == "0");

    let mut has_caption = false;
    let mut has_thead_or_tfoot = false;
    let mut has_th = false;
    let mut has_nested_table = false;
    let mut non_empty_rows = 0usize;
    let mut multi_cell_rows = 0usize;
    let mut max_cols = 0usize;
    let mut visited = 0usize;

    // Collect direct section containers and rows (iteratively).
    let mut row_nodes = Vec::new();
    for child in table_el.children() {
        let Some(child_el) = child.value().as_element() else {
            continue;
        };
        let tag = child_el.name().to_ascii_lowercase();
        if should_skip_element(&tag, child_el) {
            continue;
        }
        match tag.as_str() {
            "caption" => has_caption = true,
            "thead" | "tfoot" => {
                has_thead_or_tfoot = true;
                for sub in child.children() {
                    if let Some(sub_el) = sub.value().as_element()
                        && sub_el.name().eq_ignore_ascii_case("tr")
                        && !should_skip_element("tr", sub_el)
                    {
                        row_nodes.push(sub);
                    }
                }
            }
            "tbody" => {
                for sub in child.children() {
                    if let Some(sub_el) = sub.value().as_element()
                        && sub_el.name().eq_ignore_ascii_case("tr")
                        && !should_skip_element("tr", sub_el)
                    {
                        row_nodes.push(sub);
                    }
                }
            }
            "tr" => row_nodes.push(child),
            _ => {}
        }
    }

    for tr in row_nodes {
        if visited >= MAX_TABLE_SCAN_NODES {
            break;
        }
        let mut cell_count = 0usize;
        let mut row_cols = 0usize;

        for cell in tr.children() {
            let Some(cell_el) = cell.value().as_element() else {
                continue;
            };
            let cell_tag = cell_el.name().to_ascii_lowercase();
            if !matches!(cell_tag.as_str(), "td" | "th") || should_skip_element(&cell_tag, cell_el)
            {
                continue;
            }
            if cell_tag == "th" {
                has_th = true;
            }
            cell_count += 1;
            row_cols = row_cols.saturating_add(parse_colspan(cell_el)).min(MAX_TABLE_COLS);

            // Bounded iterative scan inside the cell for nested tables or interactive form controls.
            let mut stack: Vec<_> = cell.children().collect();
            while let Some(node) = stack.pop() {
                if visited >= MAX_TABLE_SCAN_NODES {
                    break;
                }
                visited += 1;
                let Some(inner_el) = node.value().as_element() else {
                    continue;
                };
                let inner_tag = inner_el.name().to_ascii_lowercase();
                if should_skip_element(&inner_tag, inner_el) {
                    continue;
                }
                if inner_tag == "table" {
                    has_nested_table = true;
                    continue;
                }
                if matches!(inner_tag.as_str(), "select" | "textarea" | "button")
                    || (inner_tag == "input"
                        && !inner_el
                            .attr("type")
                            .is_some_and(|t| t.trim().eq_ignore_ascii_case("hidden")))
                {
                    return false;
                }
                for grand in node.children() {
                    stack.push(grand);
                }
            }
        }

        if cell_count > 0 {
            non_empty_rows += 1;
            if cell_count >= 2 {
                multi_cell_rows += 1;
            }
            max_cols = max_cols.max(row_cols);
        }
    }

    if non_empty_rows < 2 || max_cols < 2 || multi_cell_rows == 0 {
        return false;
    }

    let strong_data_signal = has_th || has_caption || has_thead_or_tfoot;
    if has_nested_table && !strong_data_signal {
        return false;
    }
    if border_zero && !strong_data_signal {
        return false;
    }

    true
}

fn should_skip_element(tag: &str, el: &scraper::node::Element) -> bool {
    if el.attr("hidden").is_some() {
        return true;
    }
    matches!(
        tag,
        "head" | "title" | "script" | "style" | "noscript" | "template" | "svg"
    )
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_url() -> Url {
        Url::parse("https://example.com/dir/page.html").unwrap()
    }

    #[test]
    fn parses_headings_paragraphs_lists_pre_hr_images_and_skips_hidden() {
        let html = r#"
        <!doctype html>
        <html>
          <head>
            <title>  Moja   Strona  </title>
            <style>body { color: red; }</style>
            <script>alert('xss')</script>
          </head>
          <body>
            <h1>Nagłówek</h1>
            <p>Akapit z <a href="sub.html">linkiem</a> i <a href="javascript:evil()">złym</a>.</p>
            <div hidden>Ukryty tekst</div>
            <svg><text>SVG</text></svg>
            <noscript>Brak JS</noscript>
            <template><p>Szablon</p></template>
            <ol>
              <li>Pierwszy
                <ul>
                  <li>Podpunkt</li>
                </ul>
              </li>
              <li>Drugi</li>
            </ol>
            <hr>
            <pre>  linia 1
  linia 2</pre>
            <img src="/img/logo.png" alt="Logo">
          </body>
        </html>
        "#;

        let page = parse_html(html, &base_url());
        assert_eq!(page.title, "Moja Strona");
        assert_eq!(
            page.blocks,
            vec![
                Block::Heading {
                    level: 1,
                    spans: vec![Span::Text("Nagłówek".to_string())],
                },
                Block::Paragraph(vec![
                    Span::Text("Akapit z ".to_string()),
                    Span::Link {
                        text: "linkiem".to_string(),
                        url: Url::parse("https://example.com/dir/sub.html").unwrap(),
                    },
                    Span::Text(" i złym.".to_string()),
                ]),
                Block::ListItem {
                    depth: 0,
                    marker: "1.".to_string(),
                    spans: vec![Span::Text("Pierwszy".to_string())],
                },
                Block::ListItem {
                    depth: 1,
                    marker: "•".to_string(),
                    spans: vec![Span::Text("Podpunkt".to_string())],
                },
                Block::ListItem {
                    depth: 0,
                    marker: "2.".to_string(),
                    spans: vec![Span::Text("Drugi".to_string())],
                },
                Block::Rule,
                Block::Preformatted("  linia 1\n  linia 2".to_string()),
                Block::Image {
                    alt: "Logo".to_string(),
                    url: Url::parse("https://example.com/img/logo.png").unwrap(),
                },
            ]
        );
    }

    #[test]
    fn skips_title_element_placed_inside_body() {
        let html = "<html><head></head><body><header><title>http://info.cern.ch</title></header><h1>First</h1></body></html>";
        let page = parse_html(html, &base_url());
        assert_eq!(page.title, "http://info.cern.ch");
        assert_eq!(
            page.blocks,
            vec![Block::Heading {
                level: 1,
                spans: vec![Span::Text("First".to_string())],
            }]
        );
    }

    #[test]
    fn parses_forms_fields_labels_select_textarea_and_hidden() {
        let html = r#"
        <html><body>
          <form method="POST" action="/login">
            <input type="hidden" name="csrf" value="tok123">
            <label for="u">Użytkownik</label>
            <input id="u" type="text" name="user" value="alice">
            <label for="p">Hasło</label>
            <input id="p" type="password" name="pass" value="secret">
            <input type="checkbox" name="rem" checked>
            <input type="radio" name="role" value="admin" checked>
            <select name="lang">
              <option value="en">English</option>
              <option value="pl" selected>Polski</option>
            </select>
            <textarea name="bio">Witaj</textarea>
            <button type="submit" name="go" value="1">Zaloguj</button>
          </form>
        </body></html>
        "#;

        let page = parse_html(html, &base_url());
        assert_eq!(page.forms.len(), 1);
        let form = &page.forms[0];
        assert_eq!(form.method, FormMethod::Post);
        assert_eq!(form.action.as_str(), "https://example.com/login");
        assert_eq!(form.fields.len(), 8);

        assert_eq!(form.fields[0].kind, FieldKind::Hidden);
        assert_eq!(form.fields[0].value, "tok123");
        assert_eq!(form.fields[1].label, "Użytkownik");
        assert_eq!(form.fields[2].kind, FieldKind::Password);
        assert_eq!(form.fields[3].kind, FieldKind::Checkbox { checked: true });
        assert_eq!(form.fields[4].kind, FieldKind::Radio { checked: true });
        assert_eq!(form.fields[5].value, "pl");
        assert_eq!(form.fields[6].kind, FieldKind::TextArea);
        assert_eq!(form.fields[6].value, "Witaj");
        assert_eq!(form.fields[7].kind, FieldKind::Submit);
        assert_eq!(form.fields[7].label, "Zaloguj");

        // Hidden field (index 0) must NOT produce a visible Block::Field.
        let field_blocks: Vec<(usize, usize)> = page
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Field { form, field } => Some((*form, *field)),
                _ => None,
            })
            .collect();
        assert_eq!(
            field_blocks,
            vec![(0, 1), (0, 2), (0, 3), (0, 4), (0, 5), (0, 6), (0, 7)]
        );
    }

    #[test]
    fn resolves_links_with_base_href_and_unwraps_ddg() {
        let html = r#"
        <html>
          <head><base href="https://cdn.example.org/docs/"></head>
          <body>
            <p><a href="guide.html">Guide</a></p>
            <p><a href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F">Rust</a></p>
          </body>
        </html>
        "#;

        let page = parse_html(html, &base_url());
        assert_eq!(
            page.blocks,
            vec![
                Block::Paragraph(vec![Span::Link {
                    text: "Guide".to_string(),
                    url: Url::parse("https://cdn.example.org/docs/guide.html").unwrap(),
                }]),
                Block::Paragraph(vec![Span::Link {
                    text: "Rust".to_string(),
                    url: Url::parse("https://rust-lang.org/").unwrap(),
                }]),
            ]
        );
    }

    #[test]
    fn renders_layout_table_rows_as_separate_blocks() {
        let html = r#"
        <table border="0">
          <tr><td>1.</td><td><a href="https://news.ycombinator.com">HN</a></td></tr>
          <tr><td>2.</td><td>Second item</td></tr>
        </table>
        "#;

        let page = parse_html(html, &base_url());
        assert_eq!(page.blocks.len(), 2);
        assert_eq!(
            page.blocks[0],
            Block::Paragraph(vec![
                Span::Text("1. | ".to_string()),
                Span::Link {
                    text: "HN".to_string(),
                    url: Url::parse("https://news.ycombinator.com/").unwrap(),
                },
            ])
        );
        assert_eq!(
            page.blocks[1],
            Block::Paragraph(vec![Span::Text("2. | Second item".to_string())])
        );
    }

    #[test]
    fn parses_data_tables_with_caption_headers_colspan_and_nested_content() {
        let html = r#"
        <html><body>
          <main>
            <table class="wikitable">
              <caption>Ludność Polski</caption>
              <tr><th colspan="2">Podsumowanie</th></tr>
              <tr><th>Rok</th><th>Liczba</th></tr>
              <tr>
                <td>1978</td>
                <td><a href="/wiki/1978">35 061 000</a></td>
              </tr>
              <tr>
                <td>2024</td>
                <td><table><tr><td>37 mln</td><td>szac.</td></tr></table></td>
              </tr>
            </table>
            <table role="presentation">
              <tr><th>Ignorowana</th><th>Ramka</th></tr>
              <tr><td>A</td><td>B</td></tr>
            </table>
            <table>
              <tr><td>Login</td><td><input type="text" name="u"></td></tr>
              <tr><td>Hasło</td><td><input type="password" name="p"></td></tr>
            </table>
          </main>
        </body></html>
        "#;

        let page = parse_html(html, &base_url());
        let tables: Vec<&Table> = page
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Table(t) => Some(t),
                _ => None,
            })
            .collect();
        // Only the wikitable is a data table; role=presentation and form-layout tables are not.
        assert_eq!(tables.len(), 1);
        let t = tables[0];
        assert_eq!(t.caption, Some(vec![Span::Text("Ludność Polski".into())]));
        assert_eq!(t.rows.len(), 4);
        assert!(t.rows[0].is_header);
        assert_eq!(t.rows[0].cells[0].colspan, 2);
        assert!(t.rows[1].is_header);
        assert!(!t.rows[2].is_header);
        assert_eq!(
            t.rows[2].cells[1].spans,
            vec![Span::Link {
                text: "35 061 000".into(),
                url: Url::parse("https://example.com/wiki/1978").unwrap(),
            }]
        );
        // Nested table inside a data table cell is flattened inline.
        assert_eq!(
            t.rows[3].cells[1].spans,
            vec![Span::Text("37 mln szac.".into())]
        );

        // Data table is preserved in reader mode too.
        let reader = page.reader_blocks.as_ref().expect("reader blocks");
        assert!(reader.iter().any(|b| matches!(b, Block::Table(_))));
    }

    #[test]
    fn hostile_tables_are_bounded_and_do_not_hang_or_overflow() {
        // Huge colspan + thousands of columns + deep table nesting.
        let mut html = String::from("<html><body><table><tr><th colspan=\"99999999\">H</th></tr><tr>");
        for i in 0..2000 {
            html.push_str(&format!("<td>c{i}</td>"));
        }
        html.push_str("</tr></table>");
        for _ in 0..200 {
            html.push_str("<table><tr><td>");
        }
        html.push_str("deep");
        for _ in 0..200 {
            html.push_str("</td></tr></table>");
        }
        html.push_str("</body></html>");

        let page = parse_html(&html, &base_url());
        let table = page
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Table(t) => Some(t),
                _ => None,
            })
            .expect("bounded table parsed");
        assert_eq!(table.rows[0].cells[0].colspan, MAX_TABLE_COLS);
        assert_eq!(table.rows[1].cells.len(), MAX_TABLE_COLS);
    }

    #[test]
    fn preserves_image_and_adds_link_when_anchor_wraps_only_image() {
        let html = r#"
        <body>
          <p><a href="https://news.ycombinator.com"><img src="/y18.svg" alt=""></a></p>
          <p><a href="/wiki/File:Cat.jpg"><img src="/cat.jpg" alt="Kot"></a></p>
          <p><a href="/article">Tekst <img src="/icon.png" alt="ikona"></a></p>
        </body>
        "#;

        let page = parse_html(html, &base_url());
        assert_eq!(
            page.blocks,
            vec![
                Block::Image {
                    alt: String::new(),
                    url: Url::parse("https://example.com/y18.svg").unwrap(),
                },
                Block::Paragraph(vec![Span::Link {
                    text: "link".to_string(),
                    url: Url::parse("https://news.ycombinator.com/").unwrap(),
                }]),
                Block::Image {
                    alt: "Kot".to_string(),
                    url: Url::parse("https://example.com/cat.jpg").unwrap(),
                },
                Block::Paragraph(vec![Span::Link {
                    text: "Kot".to_string(),
                    url: Url::parse("https://example.com/wiki/File:Cat.jpg").unwrap(),
                }]),
                Block::Paragraph(vec![Span::Link {
                    text: "Tekst".to_string(),
                    url: Url::parse("https://example.com/article").unwrap(),
                }]),
                Block::Image {
                    alt: "ikona".to_string(),
                    url: Url::parse("https://example.com/icon.png").unwrap(),
                },
            ]
        );
    }

    #[test]
    fn skips_table_separators_for_empty_cells() {
        let html = r#"
        <table>
          <tr><td></td><td>1.</td><td></td><td>   </td><td>Tytuł</td><td></td></tr>
        </table>
        "#;

        let page = parse_html(html, &base_url());
        assert_eq!(
            page.blocks,
            vec![Block::Paragraph(vec![Span::Text("1. | Tytuł".to_string())])]
        );
    }

    #[test]
    fn inserts_space_for_block_elements_inside_table_cells() {
        let html = r#"
        <table>
          <tr>
            <td><p>koniec.</p><p>Następne</p><div>trzecie</div>czwarte<br>piąte</td>
          </tr>
        </table>
        "#;

        let page = parse_html(html, &base_url());
        assert_eq!(
            page.blocks,
            vec![Block::Paragraph(vec![Span::Text(
                "koniec. Następne trzecie czwarte piąte".to_string()
            )])]
        );
    }

    #[test]
    fn empty_html_produces_js_hint() {
        let page = parse_html("<html><body><script>boot()</script></body></html>", &base_url());
        assert_eq!(
            page.blocks,
            vec![Block::Paragraph(vec![Span::Text(
                EMPTY_PAGE_MESSAGE.to_string()
            )])]
        );
    }

    #[test]
    fn plain_text_returns_preformatted() {
        let page = parse_plain_text("hello\n\x1b[31mworld", &base_url());
        assert_eq!(
            page.blocks,
            vec![Block::Preformatted("hello\n[31mworld".to_string())]
        );
    }

    #[test]
    fn deeply_nested_dom_does_not_overflow_stack() {
        // Run on a small 512 KiB stack so any recursive DOM traversal would overflow immediately.
        let handle = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                let depth = 10_000;
                let mut html = String::with_capacity(depth * 11 + 32);
                html.push_str("<html><body>");
                for _ in 0..depth {
                    html.push_str("<div>");
                }
                html.push_str("ok");
                for _ in 0..depth {
                    html.push_str("</div>");
                }
                html.push_str("</body></html>");

                parse_html(&html, &base_url())
            })
            .unwrap();

        let page = handle.join().unwrap();
        assert_eq!(
            page.blocks,
            vec![Block::Paragraph(vec![Span::Text("ok".to_string())])]
        );
    }

    #[test]
    fn reader_mode_extracts_main_and_article_and_role_main() {
        // Wikipedia-like structure: outer header/nav/footer, <main> with inner <header> (title) and inner <nav>.
        let wiki_html = r##"
        <html><body>
          <header class="vector-header"><a href="/home">Wiki</a></header>
          <nav class="vector-main-menu-landmark"><a href="/menu">Menu</a></nav>
          <main id="content" class="mw-body">
            <header class="mw-body-header"><h1>Rust (język programowania)</h1></header>
            <nav aria-label="Spis treści"><a href="#toc">Spis</a></nav>
            <p>Rust to wieloparadygmatowy język programowania.</p>
            <aside>Ramka boczna</aside>
          </main>
          <footer id="footer">Licencja CC</footer>
        </body></html>
        "##;
        let wiki = parse_html(wiki_html, &base_url());
        let reader = wiki.reader_blocks.as_ref().expect("reader blocks for main");
        let reader_text = format!("{reader:?}");
        assert!(reader_text.contains("Rust (język programowania)"));
        assert!(reader_text.contains("wieloparadygmatowy"));
        assert!(!reader_text.contains("Menu"));
        assert!(!reader_text.contains("Spis"));
        assert!(!reader_text.contains("Ramka boczna"));
        assert!(!reader_text.contains("Licencja CC"));

        // role="main" without <main> tag.
        let role_html = r#"
        <html><body>
          <header>Nagłówek</header>
          <div role="main"><p>Główna treść</p></div>
          <footer>Stopka</footer>
        </body></html>
        "#;
        let role_page = parse_html(role_html, &base_url());
        let role_reader = role_page
            .reader_blocks
            .as_ref()
            .expect("reader blocks for role=main");
        assert_eq!(
            role_reader,
            &vec![Block::Paragraph(vec![Span::Text("Główna treść".into())])]
        );

        // <article> without <main>.
        let article_html = r#"
        <html><body>
          <nav>Nawigacja</nav>
          <article><h2>Artykuł</h2><p>Akapit</p></article>
          <aside>Powiązane</aside>
        </body></html>
        "#;
        let article_page = parse_html(article_html, &base_url());
        let article_reader = article_page
            .reader_blocks
            .as_ref()
            .expect("reader blocks for article");
        let art_text = format!("{article_reader:?}");
        assert!(art_text.contains("Artykuł"));
        assert!(art_text.contains("Akapit"));
        assert!(!art_text.contains("Nawigacja"));
        assert!(!art_text.contains("Powiązane"));
    }

    #[test]
    fn reader_mode_strips_chrome_without_main_and_falls_back_when_empty() {
        let no_main_html = r#"
        <html><body>
          <header>Logo</header>
          <nav>Linki</nav>
          <div class="sidebar">Panel boczny</div>
          <ul class="menu"><li>Opcja 1</li></ul>
          <div class="content">
            <h1>Wiadomość</h1>
            <p>Właściwy tekst bez znacznika main.</p>
          </div>
          <footer>Stopka</footer>
        </body></html>
        "#;
        let page = parse_html(no_main_html, &base_url());
        let reader = page
            .reader_blocks
            .as_ref()
            .expect("non-empty reader blocks");
        let text = format!("{reader:?}");
        assert!(text.contains("Wiadomość"));
        assert!(text.contains("Właściwy tekst"));
        assert!(!text.contains("Logo"));
        assert!(!text.contains("Linki"));
        assert!(!text.contains("Panel boczny"));
        assert!(!text.contains("Opcja 1"));
        assert!(!text.contains("Stopka"));

        // Page where everything is inside header/footer -> reader_blocks must be None (fallback).
        let only_chrome_html = r#"
        <html><body>
          <header><h1>Tylko nagłówek</h1></header>
          <footer>Stopka</footer>
        </body></html>
        "#;
        let fallback = parse_html(only_chrome_html, &base_url());
        assert!(fallback.reader_blocks.is_none());
        assert_eq!(fallback.active_blocks(true), fallback.blocks.as_slice());

        // Empty <main> with content outside -> reader_blocks must be None (fallback).
        let empty_main_html = r#"
        <html><body>
          <main></main>
          <p>Treść poza pustym main</p>
        </body></html>
        "#;
        let empty_main = parse_html(empty_main_html, &base_url());
        assert!(empty_main.reader_blocks.is_none());
        assert_eq!(empty_main.active_blocks(true), empty_main.blocks.as_slice());
    }

    #[test]
    fn reader_mode_preserves_form_indices_in_both_modes() {
        let html = r#"
        <html><body>
          <header>
            <form action="/search"><input type="text" name="q" value="top"></form>
          </header>
          <main>
            <form method="POST" action="/login">
              <input type="hidden" name="csrf" value="abc">
              <input type="text" name="user" value="jan">
              <button type="submit">Wyślij</button>
            </form>
          </main>
        </body></html>
        "#;
        let page = parse_html(html, &base_url());
        assert_eq!(page.forms.len(), 2);
        let reader = page.reader_blocks.as_ref().expect("reader blocks");
        let reader_fields: Vec<(usize, usize)> = reader
            .iter()
            .filter_map(|b| match b {
                Block::Field { form, field } => Some((*form, *field)),
                _ => None,
            })
            .collect();
        // Form index 1 is the <main> form; field 0 is hidden, fields 1 and 2 are visible.
        assert_eq!(reader_fields, vec![(1, 1), (1, 2)]);
        assert_eq!(page.forms[1].fields[0].value, "abc");
        assert_eq!(page.forms[1].fields[1].value, "jan");
    }

    #[test]
    fn reader_mode_hides_wikipedia_and_generic_language_lists() {
        let wiki_html = r#"
        <html><body>
          <main id="content" class="mw-body">
            <header class="mw-body-header vector-page-titlebar">
              <h1 id="firstHeading">Rust (język programowania)</h1>
              <div id="p-lang-btn" class="vector-dropdown mw-portlet mw-portlet-lang">
                <div class="vector-dropdown-content">
                  <ul class="vector-menu-content-list">
                    <li class="interlanguage-link"><a href="https://de.wikipedia.org/wiki/Rust" lang="de" hreflang="de">Deutsch</a></li>
                    <li class="interlanguage-link"><a href="https://en.wikipedia.org/wiki/Rust" lang="en" hreflang="en">English</a></li>
                    <li class="interlanguage-link"><a href="https://fr.wikipedia.org/wiki/Rust" lang="fr" hreflang="fr">Français</a></li>
                  </ul>
                </div>
              </div>
            </header>
            <ul class="plain-langs">
              <li><a href="https://es.example.org/rust" hreflang="es">Español</a></li>
              <li><a href="https://it.example.org/rust" hreflang="it">Italiano</a></li>
              <li><a href="https://ja.example.org/rust" hreflang="ja">日本語</a></li>
            </ul>
            <p>Rust to język programowania skupiony na bezpieczeństwie pamięci.</p>
            <ul>
              <li><a href="/a">Dokumentacja</a></li>
              <li><a href="/b">Społeczność</a></li>
              <li><a href="/c">Narzędzia</a></li>
            </ul>
          </main>
        </body></html>
        "#;

        let page = parse_html(wiki_html, &base_url());
        let reader = page.reader_blocks.as_ref().expect("reader blocks");
        let text = format!("{reader:?}");
        assert!(text.contains("Rust (język programowania)"));
        assert!(text.contains("bezpieczeństwie pamięci"));
        assert!(text.contains("Dokumentacja"));
        assert!(!text.contains("Deutsch"));
        assert!(!text.contains("English"));
        assert!(!text.contains("Español"));
        assert!(!text.contains("Italiano"));
    }

    #[test]
    fn js_snapshot_parses_standalone_controls_clickables_and_masked_passwords() {
        let html = r#"
        <html><body>
          <input type="text" name="q" value="abc" data-termweb-id="1">
          <input type="password" name="pw" value="NEVER_READ" data-termweb-id="2" data-termweb-pw-len="7">
          <button type="button" data-termweb-id="3">Dodaj</button>
          <div role="button" data-termweb-id="4" data-termweb-clickable="1">Kliknij mnie</div>
          <a data-termweb-id="5" data-termweb-clickable="1">Link bez href</a>
        </body></html>
        "#;

        // Static mode ignores data-termweb-* attributes completely.
        let static_page = parse_html(html, &base_url());
        assert_eq!(static_page.snapshot_id, None);
        assert!(static_page.forms.is_empty());

        // JS snapshot mode exposes standalone controls, buttons, clickables, and masks password.
        let js_page = parse_html_with_js_snapshot(html, &base_url(), 42);
        assert_eq!(js_page.snapshot_id, Some(42));
        assert_eq!(js_page.forms.len(), 1);
        assert!(js_page.forms[0].is_implicit);
        assert_eq!(js_page.forms[0].fields.len(), 3);
        assert_eq!(js_page.forms[0].fields[0].dom_id.as_deref(), Some("1"));
        assert_eq!(js_page.forms[0].fields[0].value, "abc");
        assert_eq!(js_page.forms[0].fields[1].dom_id.as_deref(), Some("2"));
        assert_eq!(js_page.forms[0].fields[1].value, "");
        assert_eq!(js_page.forms[0].fields[1].password_len, Some(7));
        assert_eq!(js_page.forms[0].fields[2].kind, FieldKind::Button);
        assert_eq!(js_page.forms[0].fields[2].label, "Dodaj");
        assert_eq!(js_page.forms[0].fields[2].dom_id.as_deref(), Some("3"));

        let clickables: Vec<(&str, &str)> = js_page
            .blocks
            .iter()
            .flat_map(|b| match b {
                Block::Paragraph(spans) => spans.as_slice(),
                _ => &[],
            })
            .filter_map(|s| match s {
                Span::Clickable { text, dom_id } => Some((text.as_str(), dom_id.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            clickables,
            vec![("Kliknij mnie", "4"), ("Link bez href", "5")]
        );
    }
}
