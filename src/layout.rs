use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use url::Url;

use crate::engine::{Block, Field, FieldKind, Page, Span};
use crate::sanitize::{sanitize_inline, sanitize_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Link,
    Image,
    Field { form: usize, field: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub number: usize,
    pub kind: TargetKind,
    #[allow(dead_code)] // Useful for upcoming link list / media integration.
    pub label: String,
    pub url: Url,
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentStyle {
    Normal,
    Heading(u8),
    Preformatted,
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub target_index: Option<usize>,
    pub style: SegmentStyle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaidOutLine {
    pub segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageLayout {
    pub width: usize,
    pub lines: Vec<LaidOutLine>,
    pub targets: Vec<Target>,
}

pub fn layout_page(page: &Page, width: usize) -> PageLayout {
    let max_width = width.max(1);
    let mut builder = LayoutBuilder::new(max_width);

    for block in &page.blocks {
        match block {
            Block::Heading { level, spans } => {
                let prefix = format!("{} ", "#".repeat((*level).clamp(1, 6) as usize));
                builder.layout_inline(spans, SegmentStyle::Heading(*level), &prefix, "");
                builder.push_blank_line();
            }
            Block::Paragraph(spans) => {
                builder.layout_inline(spans, SegmentStyle::Normal, "", "");
                builder.push_blank_line();
            }
            Block::ListItem {
                depth,
                marker,
                spans,
            } => {
                let indent = "  ".repeat(*depth as usize);
                let first_prefix = format!("{indent}{marker} ");
                let cont_prefix = " ".repeat(first_prefix.width());
                builder.layout_inline(spans, SegmentStyle::Normal, &first_prefix, &cont_prefix);
            }
            Block::Preformatted(text) => {
                let clean = sanitize_text(text);
                for raw_line in clean.split('\n') {
                    builder.push_hard_wrapped(raw_line, SegmentStyle::Preformatted, None);
                }
                builder.push_blank_line();
            }
            Block::Image { alt, url } => {
                let clean_alt = sanitize_inline(alt);
                let target_index = builder.register_target(
                    TargetKind::Image,
                    if clean_alt.is_empty() {
                        url.as_str().to_string()
                    } else {
                        clean_alt.clone()
                    },
                    url.clone(),
                );
                let number = target_index + 1;
                let text = if clean_alt.is_empty() {
                    format!("[obraz] [{number}]")
                } else {
                    format!("[obraz: {clean_alt}] [{number}]")
                };
                builder.push_hard_wrapped(&text, SegmentStyle::Normal, Some(target_index));
                builder.push_blank_line();
            }
            Block::Field {
                form: form_idx,
                field: field_idx,
            } => {
                let Some(form) = page.forms.get(*form_idx) else {
                    continue;
                };
                let Some(field) = form.fields.get(*field_idx) else {
                    continue;
                };
                if matches!(field.kind, FieldKind::Hidden) {
                    continue;
                }

                let rendered = format_field_display(field);
                if field.disabled {
                    let text = format!("{rendered} (nieaktywne)");
                    builder.push_hard_wrapped(&text, SegmentStyle::Normal, None);
                } else {
                    let target_index = builder.register_target(
                        TargetKind::Field {
                            form: *form_idx,
                            field: *field_idx,
                        },
                        sanitize_inline(&field.label),
                        form.action.clone(),
                    );
                    let number = target_index + 1;
                    let text = format!("{rendered} [{number}]");
                    builder.push_hard_wrapped(&text, SegmentStyle::Normal, Some(target_index));
                }
            }
            Block::Rule => {
                builder.lines.push(LaidOutLine {
                    segments: vec![Segment {
                        text: "─".repeat(max_width.min(80)),
                        target_index: None,
                        style: SegmentStyle::Rule,
                    }],
                });
                builder.push_blank_line();
            }
        }
    }

    // Trim trailing blank line for clean bottom edge.
    while builder
        .lines
        .last()
        .is_some_and(|line| line.segments.is_empty())
    {
        builder.lines.pop();
    }

    PageLayout {
        width: max_width,
        lines: builder.lines,
        targets: builder.targets,
    }
}

fn format_field_display(field: &Field) -> String {
    let label = sanitize_inline(&field.label);
    let prefix = if label.is_empty() {
        String::new()
    } else {
        format!("{label}: ")
    };

    match &field.kind {
        FieldKind::Text | FieldKind::TextArea => {
            let val = sanitize_inline(&field.value);
            if val.is_empty() {
                format!("{prefix}[____]")
            } else {
                format!("{prefix}[{val}]")
            }
        }
        FieldKind::Password => {
            let count = field.value.chars().count();
            if count == 0 {
                format!("{prefix}[____]")
            } else {
                format!("{prefix}[{}]", "*".repeat(count))
            }
        }
        FieldKind::Hidden => String::new(),
        FieldKind::Checkbox { checked } => {
            let mark = if *checked { "x" } else { " " };
            if label.is_empty() {
                format!("[{mark}]")
            } else {
                format!("[{mark}] {label}")
            }
        }
        FieldKind::Radio { checked } => {
            let mark = if *checked { "*" } else { " " };
            if label.is_empty() {
                format!("({mark})")
            } else {
                format!("({mark}) {label}")
            }
        }
        FieldKind::Select { options } => {
            let current = options
                .iter()
                .find(|o| o.value == field.value)
                .map(|o| sanitize_inline(&o.label))
                .unwrap_or_else(|| sanitize_inline(&field.value));
            format!("{prefix}[{current} ▾]")
        }
        FieldKind::Submit => {
            let text = if label.is_empty() {
                "Wyślij".to_string()
            } else {
                label
            };
            format!("[[ {text} ]]")
        }
        FieldKind::File => format!("{prefix}[plik (nieobsługiwane)]"),
    }
}

struct Token {
    text: String,
    is_space: bool,
    target_index: Option<usize>,
}

struct LayoutBuilder {
    max_width: usize,
    lines: Vec<LaidOutLine>,
    targets: Vec<Target>,
}

impl LayoutBuilder {
    fn new(max_width: usize) -> Self {
        Self {
            max_width,
            lines: Vec::new(),
            targets: Vec::new(),
        }
    }

    fn register_target(&mut self, kind: TargetKind, label: String, url: Url) -> usize {
        let idx = self.targets.len();
        self.targets.push(Target {
            number: idx + 1,
            kind,
            label,
            url,
            line: usize::MAX,
        });
        idx
    }

    fn record_target_line(&mut self, target_index: Option<usize>, line_idx: usize) {
        if let Some(idx) = target_index
            && let Some(target) = self.targets.get_mut(idx)
            && target.line == usize::MAX
        {
            target.line = line_idx;
        }
    }

    fn push_blank_line(&mut self) {
        if self
            .lines
            .last()
            .is_some_and(|line| !line.segments.is_empty())
        {
            self.lines.push(LaidOutLine {
                segments: Vec::new(),
            });
        }
    }

    fn layout_inline(
        &mut self,
        spans: &[Span],
        style: SegmentStyle,
        first_prefix: &str,
        cont_prefix: &str,
    ) {
        let mut tokens = Vec::new();
        for span in spans {
            match span {
                Span::Text(text) => {
                    tokenize(&sanitize_inline(text), None, &mut tokens);
                }
                Span::Link { text, url } => {
                    let clean = sanitize_inline(text);
                    let target_index =
                        self.register_target(TargetKind::Link, clean.clone(), url.clone());
                    let number = target_index + 1;
                    let decorated = if clean.is_empty() {
                        format!("[{number}]")
                    } else {
                        format!("{clean} [{number}]")
                    };
                    tokenize(&decorated, Some(target_index), &mut tokens);
                }
            }
        }

        if tokens.is_empty() && first_prefix.is_empty() {
            return;
        }

        let mut cur_segments: Vec<Segment> = Vec::new();
        let mut cur_width: usize = 0;

        if !first_prefix.is_empty() {
            let prefix_w = first_prefix.width();
            if prefix_w < self.max_width {
                push_segment(&mut cur_segments, first_prefix, None, style);
                cur_width = prefix_w;
            }
        }

        let cont_w = if cont_prefix.width() < self.max_width {
            cont_prefix.width()
        } else {
            0
        };

        let mut pending_space: Option<Option<usize>> = None;

        for token in tokens {
            if token.is_space {
                if cur_width > 0 && pending_space.is_none() {
                    pending_space = Some(token.target_index);
                }
                continue;
            }

            let word_width = token.text.width();
            let space_width = usize::from(pending_space.is_some());

            // Fits on the current line.
            if cur_width + space_width + word_width <= self.max_width {
                if let Some(space_target) = pending_space.take() {
                    push_segment(&mut cur_segments, " ", space_target, style);
                    cur_width += 1;
                }
                let line_idx = self.lines.len();
                self.record_target_line(token.target_index, line_idx);
                push_segment(&mut cur_segments, &token.text, token.target_index, style);
                cur_width += word_width;
                continue;
            }

            // Move to next line if current line already has content.
            if cur_width > 0 {
                pending_space = None;
                self.lines.push(LaidOutLine {
                    segments: std::mem::take(&mut cur_segments),
                });
                cur_width = 0;
                if cont_w > 0 {
                    push_segment(&mut cur_segments, cont_prefix, None, style);
                    cur_width = cont_w;
                }
            } else {
                pending_space = None;
            }

            // Now if word fits on the fresh line, place it directly; otherwise hard-split it.
            if cur_width + word_width <= self.max_width {
                let line_idx = self.lines.len();
                self.record_target_line(token.target_index, line_idx);
                push_segment(&mut cur_segments, &token.text, token.target_index, style);
                cur_width += word_width;
            } else {
                for ch in token.text.chars() {
                    let ch_w = ch.width().unwrap_or(0);
                    if cur_width + ch_w > self.max_width && cur_width > 0 {
                        self.lines.push(LaidOutLine {
                            segments: std::mem::take(&mut cur_segments),
                        });
                        cur_width = 0;
                        if cont_w > 0 {
                            push_segment(&mut cur_segments, cont_prefix, None, style);
                            cur_width = cont_w;
                        }
                    }
                    let line_idx = self.lines.len();
                    self.record_target_line(token.target_index, line_idx);
                    let mut buf = [0u8; 4];
                    push_segment(
                        &mut cur_segments,
                        ch.encode_utf8(&mut buf),
                        token.target_index,
                        style,
                    );
                    cur_width += ch_w;
                }
            }
        }

        if !cur_segments.is_empty() {
            self.lines.push(LaidOutLine {
                segments: cur_segments,
            });
        }
    }

    fn push_hard_wrapped(
        &mut self,
        text: &str,
        style: SegmentStyle,
        target_index: Option<usize>,
    ) {
        if text.is_empty() {
            self.lines.push(LaidOutLine {
                segments: Vec::new(),
            });
            return;
        }

        let mut current = String::new();
        let mut cur_width = 0;

        for ch in text.chars() {
            let ch_w = ch.width().unwrap_or(0);
            if cur_width + ch_w > self.max_width && !current.is_empty() {
                let line_idx = self.lines.len();
                self.record_target_line(target_index, line_idx);
                self.lines.push(LaidOutLine {
                    segments: vec![Segment {
                        text: std::mem::take(&mut current),
                        target_index,
                        style,
                    }],
                });
                cur_width = 0;
            }
            current.push(ch);
            cur_width += ch_w;
        }

        let line_idx = self.lines.len();
        self.record_target_line(target_index, line_idx);
        self.lines.push(LaidOutLine {
            segments: vec![Segment {
                text: current,
                target_index,
                style,
            }],
        });
    }
}

fn tokenize(text: &str, target_index: Option<usize>, out: &mut Vec<Token>) {
    let mut word = String::new();
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !word.is_empty() {
                out.push(Token {
                    text: std::mem::take(&mut word),
                    is_space: false,
                    target_index,
                });
            }
            out.push(Token {
                text: " ".to_string(),
                is_space: true,
                target_index,
            });
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        out.push(Token {
            text: word,
            is_space: false,
            target_index,
        });
    }
}

fn push_segment(
    segments: &mut Vec<Segment>,
    text: &str,
    target_index: Option<usize>,
    style: SegmentStyle,
) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = segments.last_mut()
        && last.target_index == target_index
        && last.style == style
    {
        last.text.push_str(text);
        return;
    }
    segments.push(Segment {
        text: text.to_string(),
        target_index,
        style,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Form, FormEnctype, FormMethod};

    fn line_text(line: &LaidOutLine) -> String {
        line.segments.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn wraps_words_and_splits_overlong_words() {
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Test".to_string(),
            blocks: vec![Block::Paragraph(vec![Span::Text(
                "ala ma kota superdlugieslowo".to_string(),
            )])],
            forms: Vec::new(),
        };

        let layout = layout_page(&page, 10);
        let texts: Vec<String> = layout.lines.iter().map(line_text).collect();
        assert_eq!(texts, vec!["ala ma", "kota", "superdlugi", "eslowo"]);
    }

    #[test]
    fn hard_wraps_preformatted_and_preserves_indent() {
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Pre".to_string(),
            blocks: vec![Block::Preformatted("  12345678\nabc".to_string())],
            forms: Vec::new(),
        };

        let layout = layout_page(&page, 6);
        let texts: Vec<String> = layout.lines.iter().map(line_text).collect();
        assert_eq!(texts, vec!["  1234", "5678", "abc"]);
        assert_eq!(layout.lines[0].segments[0].style, SegmentStyle::Preformatted);
    }

    #[test]
    fn tracks_link_and_image_targets_with_numbers_and_segments() {
        let link_url = Url::parse("https://example.com/a").unwrap();
        let img_url = Url::parse("https://example.com/pic.png").unwrap();
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Links".to_string(),
            blocks: vec![
                Block::Paragraph(vec![
                    Span::Text("Zobacz ".to_string()),
                    Span::Link {
                        text: "artykuł".to_string(),
                        url: link_url.clone(),
                    },
                    Span::Text(" teraz.".to_string()),
                ]),
                Block::Image {
                    alt: "Wykres".to_string(),
                    url: img_url.clone(),
                },
            ],
            forms: Vec::new(),
        };

        let layout = layout_page(&page, 40);
        assert_eq!(layout.targets.len(), 2);

        assert_eq!(layout.targets[0].number, 1);
        assert_eq!(layout.targets[0].kind, TargetKind::Link);
        assert_eq!(layout.targets[0].url, link_url);
        assert_eq!(layout.targets[0].line, 0);

        assert_eq!(layout.targets[1].number, 2);
        assert_eq!(layout.targets[1].kind, TargetKind::Image);
        assert_eq!(layout.targets[1].url, img_url);
        assert_eq!(layout.targets[1].line, 2);

        assert_eq!(line_text(&layout.lines[0]), "Zobacz artykuł [1] teraz.");
        assert!(
            layout.lines[0]
                .segments
                .iter()
                .any(|s| s.target_index == Some(0) && s.text.contains("artykuł [1]"))
        );
        assert_eq!(line_text(&layout.lines[2]), "[obraz: Wykres] [2]");
        assert_eq!(layout.lines[2].segments[0].target_index, Some(1));
    }

    #[test]
    fn renders_form_fields_as_targets_and_masks_passwords() {
        let page = Page {
            url: Url::parse("https://example.com/login").unwrap(),
            title: "Login".to_string(),
            blocks: vec![
                Block::Field { form: 0, field: 0 },
                Block::Field { form: 0, field: 1 },
                Block::Field { form: 0, field: 2 },
            ],
            forms: vec![Form {
                method: FormMethod::Post,
                action: Url::parse("https://example.com/login").unwrap(),
                enctype: FormEnctype::UrlEncoded,
                fields: vec![
                    Field {
                        name: "u".into(),
                        label: "Login".into(),
                        value: "alice".into(),
                        kind: FieldKind::Text,
                        disabled: false,
                    },
                    Field {
                        name: "p".into(),
                        label: "Hasło".into(),
                        value: "tajne".into(),
                        kind: FieldKind::Password,
                        disabled: false,
                    },
                    Field {
                        name: "s".into(),
                        label: "Zaloguj".into(),
                        value: String::new(),
                        kind: FieldKind::Submit,
                        disabled: false,
                    },
                ],
            }],
        };

        let layout = layout_page(&page, 50);
        assert_eq!(layout.targets.len(), 3);
        assert_eq!(
            layout.targets[0].kind,
            TargetKind::Field { form: 0, field: 0 }
        );
        assert_eq!(
            layout.targets[1].kind,
            TargetKind::Field { form: 0, field: 1 }
        );
        assert_eq!(
            layout.targets[2].kind,
            TargetKind::Field { form: 0, field: 2 }
        );

        let texts: Vec<String> = layout.lines.iter().map(line_text).collect();
        assert_eq!(texts[0], "Login: [alice] [1]");
        assert_eq!(texts[1], "Hasło: [*****] [2]");
        assert!(!texts[1].contains("tajne"));
        assert_eq!(texts[2], "[[ Zaloguj ]] [3]");
    }

    #[test]
    fn handles_wide_unicode_characters_by_display_width() {
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Wide".to_string(),
            blocks: vec![Block::Paragraph(vec![Span::Text("日本語テスト".to_string())])],
            forms: Vec::new(),
        };

        // Each CJK char has display width 2; width 6 fits 3 chars per line.
        let layout = layout_page(&page, 6);
        let texts: Vec<String> = layout.lines.iter().map(line_text).collect();
        assert_eq!(texts, vec!["日本語", "テスト"]);
    }
}
