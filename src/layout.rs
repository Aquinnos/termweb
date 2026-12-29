use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use url::Url;

use crate::engine::static_html::MAX_TABLE_COLS;
use crate::engine::{Block, Field, FieldKind, Page, Span, Table};
use crate::i18n::{self, Language};
use crate::sanitize::{sanitize_inline, sanitize_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Link,
    Image,
    Field { form: usize, field: usize },
    Clickable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub number: usize,
    pub kind: TargetKind,
    pub label: String,
    pub url: Url,
    pub dom_id: Option<String>,
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentStyle {
    Normal,
    Heading(u8),
    Preformatted,
    Rule,
    TableBorder,
    TableHeader,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub target_index: Option<usize>,
    pub style: SegmentStyle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineBreakKind {
    /// Separate block or explicit newline.
    Hard,
    /// Soft-wrapped at whitespace between words.
    SoftSpace { prefix_bytes: usize },
    /// Soft-wrapped inside a single word or hard-wrapped block.
    SoftWord { prefix_bytes: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaidOutLine {
    pub segments: Vec<Segment>,
    pub break_from_prev: LineBreakKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchSpan {
    pub line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    pub first_line: usize,
    pub spans: Vec<MatchSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedImage {
    pub url: Url,
    pub target_index: usize,
    pub start_line: usize,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageLayout {
    pub width: usize,
    pub lines: Vec<LaidOutLine>,
    pub targets: Vec<Target>,
    pub images: Vec<PlacedImage>,
}

impl PageLayout {
    /// Returns the target index rendered at `(line_idx, col)` display column, if any.
    pub fn target_at(&self, line_idx: usize, col: usize) -> Option<usize> {
        let line = self.lines.get(line_idx)?;
        let mut cur_col = 0usize;
        for seg in &line.segments {
            let w = seg.text.width();
            if col < cur_col + w {
                return seg.target_index;
            }
            cur_col += w;
        }
        for img in &self.images {
            if img.rows > 0
                && line_idx >= img.start_line
                && line_idx < img.start_line.saturating_add(img.rows as usize)
                && col < img.cols as usize
            {
                return Some(img.target_index);
            }
        }
        None
    }
}

/// Finds all case-insensitive (Unicode-aware) occurrences of `query` in `layout`,
/// including phrases broken across soft-wrapped lines.
pub fn find_matches(layout: &PageLayout, query: &str) -> Vec<SearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }

    let needle = query.to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }

    let mut folded = String::new();
    // Maps each byte of `folded` back to `(line_idx, orig_start_byte, orig_end_byte)` in `layout.lines`.
    let mut origin: Vec<Option<(usize, usize, usize)>> = Vec::new();

    for (line_idx, line) in layout.lines.iter().enumerate() {
        let skip_bytes = if line_idx == 0 {
            0
        } else {
            match line.break_from_prev {
                LineBreakKind::Hard => {
                    folded.push('\n');
                    origin.push(None);
                    0
                }
                LineBreakKind::SoftSpace { prefix_bytes } => {
                    folded.push(' ');
                    origin.push(None);
                    prefix_bytes
                }
                LineBreakKind::SoftWord { prefix_bytes } => prefix_bytes,
            }
        };

        let mut line_byte = 0usize;
        for seg in &line.segments {
            for (rel_byte, ch) in seg.text.char_indices() {
                let orig_start = line_byte + rel_byte;
                let orig_end = orig_start + ch.len_utf8();
                if orig_start < skip_bytes {
                    continue;
                }
                for lc in ch.to_lowercase() {
                    let before = folded.len();
                    folded.push(lc);
                    for _ in before..folded.len() {
                        origin.push(Some((line_idx, orig_start, orig_end)));
                    }
                }
            }
            line_byte += seg.text.len();
        }
    }

    let mut matches = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = folded[search_from..].find(&needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let mut spans: Vec<MatchSpan> = Vec::new();

        for entry in &origin[start..end] {
            let Some((line, orig_start, orig_end)) = *entry else {
                continue;
            };
            if let Some(last) = spans.last_mut()
                && last.line == line
                && orig_start <= last.end_byte
            {
                last.end_byte = last.end_byte.max(orig_end);
            } else {
                spans.push(MatchSpan {
                    line,
                    start_byte: orig_start,
                    end_byte: orig_end,
                });
            }
        }

        if let Some(first) = spans.first() {
            matches.push(SearchMatch {
                first_line: first.line,
                spans,
            });
        }
        search_from = end;
    }

    matches
}

#[cfg(test)]
pub fn layout_page(page: &Page, width: usize) -> PageLayout {
    layout_page_with_reader(page, width, false)
}

#[cfg(test)]
pub fn layout_page_with_reader(page: &Page, width: usize, reader_mode: bool) -> PageLayout {
    layout_page_with_images(page, width, reader_mode, Language::En, |_| None)
}

pub fn layout_page_with_images<F>(
    page: &Page,
    width: usize,
    reader_mode: bool,
    lang: Language,
    mut image_size_fn: F,
) -> PageLayout
where
    F: FnMut(&Url) -> Option<(u16, u16)>,
{
    let t = i18n::strings(lang);
    let max_width = width.max(1);
    let mut builder = LayoutBuilder::new(max_width, page.url.clone());

    for block in page.active_blocks(reader_mode) {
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
                    None,
                );
                let start_line = builder.lines.len();
                if let Some((cols, rows)) = image_size_fn(url)
                    && cols > 0
                    && rows > 0
                {
                    builder.record_target_line(Some(target_index), start_line);
                    for _ in 0..rows {
                        builder.lines.push(LaidOutLine {
                            segments: Vec::new(),
                            break_from_prev: LineBreakKind::Hard,
                        });
                    }
                    builder.images.push(PlacedImage {
                        url: url.clone(),
                        target_index,
                        start_line,
                        cols,
                        rows,
                    });
                } else {
                    builder.images.push(PlacedImage {
                        url: url.clone(),
                        target_index,
                        start_line,
                        cols: 0,
                        rows: 0,
                    });
                }
                let number = target_index + 1;
                let text = if clean_alt.is_empty() {
                    format!("[{}] [{number}]", t.image_tag)
                } else {
                    format!("[{}: {clean_alt}] [{number}]", t.image_tag)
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

                let rendered = format_field_display(field, lang);
                if field.disabled {
                    let text = format!("{rendered} {}", t.field_disabled_suffix);
                    builder.push_hard_wrapped(&text, SegmentStyle::Normal, None);
                } else {
                    let target_index = builder.register_target(
                        TargetKind::Field {
                            form: *form_idx,
                            field: *field_idx,
                        },
                        sanitize_inline(&field.label),
                        form.action.clone(),
                        field.dom_id.clone(),
                    );
                    let number = target_index + 1;
                    let text = format!("{rendered} [{number}]");
                    builder.push_hard_wrapped(&text, SegmentStyle::Normal, Some(target_index));
                }
            }
            Block::Table(table) => {
                builder.layout_table(table);
                builder.push_blank_line();
            }
            Block::Rule => {
                builder.lines.push(LaidOutLine {
                    segments: vec![Segment {
                        text: "─".repeat(max_width.min(80)),
                        target_index: None,
                        style: SegmentStyle::Rule,
                    }],
                    break_from_prev: LineBreakKind::Hard,
                });
                builder.push_blank_line();
            }
            Block::EmptyNotice => {
                let spans = vec![Span::Text(t.empty_page_notice.to_owned())];
                builder.layout_inline(&spans, SegmentStyle::Normal, "", "");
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
        images: builder.images,
    }
}

fn format_field_display(field: &Field, lang: Language) -> String {
    let t = i18n::strings(lang);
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
            let count = field
                .password_len
                .unwrap_or_else(|| field.value.chars().count());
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
                t.default_submit.to_string()
            } else {
                label
            };
            format!("[[ {text} ]]")
        }
        FieldKind::Button => {
            let text = if label.is_empty() {
                t.default_button.to_string()
            } else {
                label
            };
            format!("[[ {text} ]]")
        }
        FieldKind::File => format!("{prefix}{}", t.file_unsupported_display),
    }
}

struct Token {
    text: String,
    is_space: bool,
    target_index: Option<usize>,
}

struct LayoutBuilder {
    max_width: usize,
    page_url: Url,
    lines: Vec<LaidOutLine>,
    targets: Vec<Target>,
    images: Vec<PlacedImage>,
}

impl LayoutBuilder {
    fn new(max_width: usize, page_url: Url) -> Self {
        Self {
            max_width,
            page_url,
            lines: Vec::new(),
            targets: Vec::new(),
            images: Vec::new(),
        }
    }

    fn register_target(
        &mut self,
        kind: TargetKind,
        label: String,
        url: Url,
        dom_id: Option<String>,
    ) -> usize {
        let idx = self.targets.len();
        self.targets.push(Target {
            number: idx + 1,
            kind,
            label,
            url,
            dom_id,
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
                break_from_prev: LineBreakKind::Hard,
            });
        }
    }

    fn spans_to_tokens(&mut self, spans: &[Span]) -> Vec<Token> {
        let mut tokens = Vec::new();
        for span in spans {
            match span {
                Span::Text(text) => {
                    tokenize(&sanitize_inline(text), None, &mut tokens);
                }
                Span::Link { text, url } => {
                    let clean = sanitize_inline(text);
                    let target_index =
                        self.register_target(TargetKind::Link, clean.clone(), url.clone(), None);
                    let number = target_index + 1;
                    let decorated = if clean.is_empty() {
                        format!("[{number}]")
                    } else {
                        format!("{clean} [{number}]")
                    };
                    tokenize(&decorated, Some(target_index), &mut tokens);
                }
                Span::Clickable { text, dom_id } => {
                    let clean = sanitize_inline(text);
                    let target_index = self.register_target(
                        TargetKind::Clickable,
                        clean.clone(),
                        self.page_url.clone(),
                        Some(dom_id.clone()),
                    );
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
        tokens
    }

    fn layout_inline(
        &mut self,
        spans: &[Span],
        style: SegmentStyle,
        first_prefix: &str,
        cont_prefix: &str,
    ) {
        let tokens = self.spans_to_tokens(spans);
        self.layout_tokens(tokens, style, first_prefix, style, cont_prefix);
    }

    fn layout_tokens(
        &mut self,
        tokens: Vec<Token>,
        style: SegmentStyle,
        first_prefix: &str,
        prefix_style: SegmentStyle,
        cont_prefix: &str,
    ) {
        if tokens.is_empty() && first_prefix.is_empty() {
            return;
        }

        let mut cur_segments: Vec<Segment> = Vec::new();
        let mut cur_width: usize = 0;
        let mut cur_break = LineBreakKind::Hard;

        if !first_prefix.is_empty() {
            let prefix_w = first_prefix.width();
            if prefix_w < self.max_width {
                push_segment(&mut cur_segments, first_prefix, None, prefix_style);
                cur_width = prefix_w;
            }
        }

        let (cont_w, cont_bytes) = if cont_prefix.width() < self.max_width {
            (cont_prefix.width(), cont_prefix.len())
        } else {
            (0, 0)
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
                let had_space = pending_space.take().is_some();
                self.lines.push(LaidOutLine {
                    segments: std::mem::take(&mut cur_segments),
                    break_from_prev: cur_break,
                });
                cur_break = if had_space {
                    LineBreakKind::SoftSpace {
                        prefix_bytes: cont_bytes,
                    }
                } else {
                    LineBreakKind::SoftWord {
                        prefix_bytes: cont_bytes,
                    }
                };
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
                            break_from_prev: cur_break,
                        });
                        cur_break = LineBreakKind::SoftWord {
                            prefix_bytes: cont_bytes,
                        };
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
                break_from_prev: cur_break,
            });
        }
    }

    fn layout_table(&mut self, table: &Table) {
        let caption_tokens = table
            .caption
            .as_ref()
            .map(|spans| self.spans_to_tokens(spans));

        let mut prepared_rows: Vec<PreparedTableRow> = Vec::with_capacity(table.rows.len());
        let mut num_cols = 0usize;

        for row in &table.rows {
            let mut cells = Vec::with_capacity(row.cells.len());
            let mut col = 0usize;
            for cell in &row.cells {
                if col >= MAX_TABLE_COLS {
                    break;
                }
                let colspan = cell.colspan.clamp(1, MAX_TABLE_COLS - col);
                let tokens = self.spans_to_tokens(&cell.spans);
                let natural_width = tokens_natural_width(&tokens);
                cells.push(PreparedTableCell {
                    tokens,
                    is_header: cell.is_header,
                    start_col: col,
                    colspan,
                    natural_width,
                });
                col += colspan;
            }
            if !cells.is_empty() {
                num_cols = num_cols.max(col);
                prepared_rows.push(PreparedTableRow {
                    cells,
                    is_header: row.is_header,
                });
            }
        }

        if let Some(cap) = caption_tokens
            && !cap.is_empty()
        {
            self.layout_tokens(cap, SegmentStyle::TableHeader, "", SegmentStyle::TableHeader, "");
        }

        if prepared_rows.is_empty() || num_cols == 0 {
            return;
        }

        // Pad short rows with trailing empty cells so every row covers `0..num_cols`.
        for row in &mut prepared_rows {
            let covered = row
                .cells
                .last()
                .map_or(0, |c| c.start_col + c.colspan);
            for c in covered..num_cols {
                row.cells.push(PreparedTableCell {
                    tokens: Vec::new(),
                    is_header: false,
                    start_col: c,
                    colspan: 1,
                    natural_width: 0,
                });
            }
        }

        if let Some(col_widths) = compute_column_widths(&prepared_rows, num_cols, self.max_width) {
            self.render_table_grid(&prepared_rows, &col_widths);
        } else {
            self.render_table_vertical(prepared_rows, num_cols);
        }
    }

    fn render_table_grid(&mut self, rows: &[PreparedTableRow], col_widths: &[usize]) {
        let wrapped_rows: Vec<Vec<Vec<WrappedCellLine>>> = rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|cell| {
                        let end_col = cell.start_col + cell.colspan;
                        let cell_w: usize = col_widths[cell.start_col..end_col].iter().sum::<usize>()
                            + (cell.colspan - 1) * 3;
                        let style = if cell.is_header {
                            SegmentStyle::TableHeader
                        } else {
                            SegmentStyle::Normal
                        };
                        wrap_tokens_to_width(&cell.tokens, cell_w.max(1), style)
                    })
                    .collect()
            })
            .collect();

        let row_heights: Vec<usize> = wrapped_rows
            .iter()
            .map(|cells| cells.iter().map(Vec::len).max().unwrap_or(1).max(1))
            .collect();

        // Top border.
        self.push_table_border(col_widths, None, Some(&rows[0]));

        for (row_idx, row) in rows.iter().enumerate() {
            if row_idx > 0 {
                let prev = &rows[row_idx - 1];
                let need_sep = prev.is_header
                    || row.is_header
                    || prev.has_colspan()
                    || row.has_colspan()
                    || row_heights[row_idx - 1] > 1
                    || row_heights[row_idx] > 1;
                if need_sep {
                    self.push_table_border(col_widths, Some(prev), Some(row));
                }
            }

            let height = row_heights[row_idx];
            let cell_wraps = &wrapped_rows[row_idx];

            for visual_line in 0..height {
                let line_idx = self.lines.len();
                let mut segments = Vec::new();
                push_segment(&mut segments, "│ ", None, SegmentStyle::TableBorder);

                for (cell_idx, cell) in row.cells.iter().enumerate() {
                    if cell_idx > 0 {
                        push_segment(&mut segments, " │ ", None, SegmentStyle::TableBorder);
                    }
                    let end_col = cell.start_col + cell.colspan;
                    let cell_w: usize = col_widths[cell.start_col..end_col].iter().sum::<usize>()
                        + (cell.colspan - 1) * 3;

                    if let Some((cell_segs, used_w)) = cell_wraps[cell_idx].get(visual_line) {
                        for seg in cell_segs {
                            self.record_target_line(seg.target_index, line_idx);
                            push_segment(&mut segments, &seg.text, seg.target_index, seg.style);
                        }
                        let pad = cell_w.saturating_sub(*used_w);
                        if pad > 0 {
                            push_segment(&mut segments, &" ".repeat(pad), None, SegmentStyle::Normal);
                        }
                    } else if cell_w > 0 {
                        push_segment(&mut segments, &" ".repeat(cell_w), None, SegmentStyle::Normal);
                    }
                }

                push_segment(&mut segments, " │", None, SegmentStyle::TableBorder);
                self.lines.push(LaidOutLine {
                    segments,
                    break_from_prev: LineBreakKind::Hard,
                });
            }
        }

        // Bottom border.
        self.push_table_border(col_widths, rows.last(), None);
    }

    fn push_table_border(
        &mut self,
        col_widths: &[usize],
        above: Option<&PreparedTableRow>,
        below: Option<&PreparedTableRow>,
    ) {
        let (left, right) = match (above, below) {
            (None, Some(_)) => ('┌', '┐'),
            (Some(_), Some(_)) => ('├', '┤'),
            (Some(_), None) => ('└', '┘'),
            (None, None) => ('─', '─'),
        };

        let mut border = String::new();
        border.push(left);
        for (c, &w) in col_widths.iter().enumerate() {
            for _ in 0..(w + 2) {
                border.push('─');
            }
            if c + 1 < col_widths.len() {
                let boundary = c + 1;
                let up = above.is_some_and(|r| r.has_split_at(boundary));
                let down = below.is_some_and(|r| r.has_split_at(boundary));
                let join = match (up, down) {
                    (true, true) => '┼',
                    (true, false) => '┴',
                    (false, true) => '┬',
                    (false, false) => '─',
                };
                border.push(join);
            }
        }
        border.push(right);

        self.lines.push(LaidOutLine {
            segments: vec![Segment {
                text: border,
                target_index: None,
                style: SegmentStyle::TableBorder,
            }],
            break_from_prev: LineBreakKind::Hard,
        });
    }

    fn render_table_vertical(&mut self, rows: Vec<PreparedTableRow>, num_cols: usize) {
        // Use row 0 as field labels when it is a plain 1-col-per-cell header row without targets.
        let use_first_as_headers = rows.len() > 1
            && rows[0].is_header
            && rows[0].cells.len() == num_cols
            && rows[0].cells.iter().all(|c| c.colspan == 1)
            && rows[0]
                .cells
                .iter()
                .all(|c| c.tokens.iter().all(|t| t.target_index.is_none()));

        let header_labels: Vec<String> = if use_first_as_headers {
            rows[0]
                .cells
                .iter()
                .map(|c| tokens_plain_text(&c.tokens))
                .collect()
        } else {
            Vec::new()
        };

        let rule_len = self.max_width.min(40);
        let push_rule = |lines: &mut Vec<LaidOutLine>| {
            lines.push(LaidOutLine {
                segments: vec![Segment {
                    text: "─".repeat(rule_len),
                    target_index: None,
                    style: SegmentStyle::TableBorder,
                }],
                break_from_prev: LineBreakKind::Hard,
            });
        };

        push_rule(&mut self.lines);
        let start_row = usize::from(use_first_as_headers);

        for row in rows.into_iter().skip(start_row) {
            let mut emitted_any = false;
            for cell in row.cells {
                if cell.tokens.is_empty() {
                    continue;
                }
                emitted_any = true;
                let style = if cell.is_header {
                    SegmentStyle::TableHeader
                } else {
                    SegmentStyle::Normal
                };
                let label = if !cell.is_header && cell.colspan == 1 {
                    header_labels
                        .get(cell.start_col)
                        .filter(|s| !s.is_empty())
                } else {
                    None
                };

                if let Some(lbl) = label {
                    let prefix = format!("{lbl}: ");
                    if prefix.width() + 4 <= self.max_width {
                        self.layout_tokens(
                            cell.tokens,
                            style,
                            &prefix,
                            SegmentStyle::TableHeader,
                            "  ",
                        );
                    } else {
                        self.push_hard_wrapped(&prefix, SegmentStyle::TableHeader, None);
                        self.layout_tokens(cell.tokens, style, "  ", style, "  ");
                    }
                } else {
                    self.layout_tokens(cell.tokens, style, "", style, "  ");
                }
            }
            if emitted_any {
                push_rule(&mut self.lines);
            }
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
                break_from_prev: LineBreakKind::Hard,
            });
            return;
        }

        let mut current = String::new();
        let mut cur_width = 0;
        let mut cur_break = LineBreakKind::Hard;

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
                    break_from_prev: cur_break,
                });
                cur_break = LineBreakKind::SoftWord { prefix_bytes: 0 };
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
            break_from_prev: cur_break,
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

struct PreparedTableCell {
    tokens: Vec<Token>,
    is_header: bool,
    start_col: usize,
    colspan: usize,
    natural_width: usize,
}

struct PreparedTableRow {
    cells: Vec<PreparedTableCell>,
    is_header: bool,
}

impl PreparedTableRow {
    fn has_colspan(&self) -> bool {
        self.cells.iter().any(|c| c.colspan > 1)
    }

    fn has_split_at(&self, boundary: usize) -> bool {
        self.cells.iter().any(|c| c.start_col == boundary)
    }
}

fn tokens_natural_width(tokens: &[Token]) -> usize {
    let mut width = 0usize;
    let mut pending_space = false;
    for token in tokens {
        if token.is_space {
            if width > 0 {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            width += 1;
            pending_space = false;
        }
        width += token.text.width();
    }
    width
}

fn tokens_plain_text(tokens: &[Token]) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for token in tokens {
        if token.is_space {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push_str(&token.text);
    }
    out
}

/// Computes column widths that fit inside `max_width` (including Unicode box borders),
/// or returns `None` when the table is too wide for a readable horizontal grid.
fn compute_column_widths(
    rows: &[PreparedTableRow],
    num_cols: usize,
    max_width: usize,
) -> Option<Vec<usize>> {
    const MIN_READABLE_COL_CAP: usize = 6;

    // Overhead: "│ " (2) + " │ " * (n - 1) + " │" (2) = 3 * n + 1.
    let overhead = num_cols.checked_mul(3)?.checked_add(1)?;
    if overhead >= max_width {
        return None;
    }
    let avail = max_width - overhead;

    let mut col_nat = vec![0usize; num_cols];
    // Pass 1: single-column cells determine base natural widths.
    for row in rows {
        for cell in &row.cells {
            if cell.colspan == 1 && cell.start_col < num_cols {
                col_nat[cell.start_col] = col_nat[cell.start_col].max(cell.natural_width);
            }
        }
    }
    // Pass 2: multi-column cells expand spanned columns only when wider than combined width.
    for row in rows {
        for cell in &row.cells {
            if cell.colspan > 1 && cell.start_col + cell.colspan <= num_cols {
                let end = cell.start_col + cell.colspan;
                let span_w: usize =
                    col_nat[cell.start_col..end].iter().sum::<usize>() + (cell.colspan - 1) * 3;
                if cell.natural_width > span_w {
                    let deficit = cell.natural_width - span_w;
                    let each = deficit / cell.colspan;
                    let rem = deficit % cell.colspan;
                    for (offset, w) in col_nat[cell.start_col..end].iter_mut().enumerate() {
                        *w += each + usize::from(offset < rem);
                    }
                }
            }
        }
    }
    for w in &mut col_nat {
        *w = (*w).max(1);
    }

    let col_min: Vec<usize> = col_nat
        .iter()
        .map(|&w| w.clamp(1, MIN_READABLE_COL_CAP))
        .collect();
    let total_min: usize = col_min.iter().sum();
    if total_min > avail {
        return None;
    }

    let total_nat: usize = col_nat.iter().sum();
    if total_nat <= avail {
        return Some(col_nat);
    }

    let mut widths = col_min;
    let extra = avail - total_min;
    let wants: Vec<usize> = col_nat
        .iter()
        .zip(widths.iter())
        .map(|(&n, &m)| n.saturating_sub(m))
        .collect();
    let total_want: usize = wants.iter().sum();

    if total_want > 0 {
        let mut assigned = 0usize;
        for (c, &want) in wants.iter().enumerate() {
            let share = ((extra as u128 * want as u128) / total_want as u128) as usize;
            let add = share.min(want);
            widths[c] += add;
            assigned += add;
        }
        let mut rem = extra.saturating_sub(assigned);
        let mut order: Vec<usize> = (0..num_cols).collect();
        order.sort_by(|&a, &b| {
            let rem_a = col_nat[a].saturating_sub(widths[a]);
            let rem_b = col_nat[b].saturating_sub(widths[b]);
            rem_b.cmp(&rem_a).then_with(|| a.cmp(&b))
        });
        for c in order {
            if rem == 0 {
                break;
            }
            if widths[c] < col_nat[c] {
                widths[c] += 1;
                rem -= 1;
            }
        }
    }

    Some(widths)
}

type WrappedCellLine = (Vec<Segment>, usize);

fn wrap_tokens_to_width(
    tokens: &[Token],
    max_w: usize,
    style: SegmentStyle,
) -> Vec<WrappedCellLine> {
    let mut lines: Vec<(Vec<Segment>, usize)> = Vec::new();
    let mut cur_segs: Vec<Segment> = Vec::new();
    let mut cur_w = 0usize;
    let mut pending_space: Option<Option<usize>> = None;

    for token in tokens {
        if token.is_space {
            if cur_w > 0 && pending_space.is_none() {
                pending_space = Some(token.target_index);
            }
            continue;
        }

        let word_w = token.text.width();
        let space_w = usize::from(pending_space.is_some());

        if cur_w + space_w + word_w <= max_w {
            if let Some(space_target) = pending_space.take() {
                push_segment(&mut cur_segs, " ", space_target, style);
                cur_w += 1;
            }
            push_segment(&mut cur_segs, &token.text, token.target_index, style);
            cur_w += word_w;
            continue;
        }

        if cur_w > 0 {
            pending_space = None;
            lines.push((std::mem::take(&mut cur_segs), cur_w));
            cur_w = 0;
        } else {
            pending_space = None;
        }

        if word_w <= max_w {
            push_segment(&mut cur_segs, &token.text, token.target_index, style);
            cur_w = word_w;
        } else {
            for ch in token.text.chars() {
                let ch_w = ch.width().unwrap_or(0);
                if cur_w + ch_w > max_w && cur_w > 0 {
                    lines.push((std::mem::take(&mut cur_segs), cur_w));
                    cur_w = 0;
                }
                let mut buf = [0u8; 4];
                push_segment(
                    &mut cur_segs,
                    ch.encode_utf8(&mut buf),
                    token.target_index,
                    style,
                );
                cur_w += ch_w;
            }
        }
    }

    if !cur_segs.is_empty() {
        lines.push((cur_segs, cur_w));
    }

    lines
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
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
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
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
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
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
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
        assert_eq!(line_text(&layout.lines[2]), "[image: Wykres] [2]");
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
            reader_blocks: None,
            forms: vec![Form {
                method: FormMethod::Post,
                action: Url::parse("https://example.com/login").unwrap(),
                enctype: FormEnctype::UrlEncoded,
                is_implicit: false,
                fields: vec![
                    Field {
                        name: "u".into(),
                        label: "Login".into(),
                        value: "alice".into(),
                        kind: FieldKind::Text,
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                    Field {
                        name: "p".into(),
                        label: "Hasło".into(),
                        value: "tajne".into(),
                        kind: FieldKind::Password,
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                    Field {
                        name: "s".into(),
                        label: "Zaloguj".into(),
                        value: String::new(),
                        kind: FieldKind::Submit,
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                ],
            }],
            snapshot_id: None,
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
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
        };

        // Each CJK char has display width 2; width 6 fits 3 chars per line.
        let layout = layout_page(&page, 6);
        let texts: Vec<String> = layout.lines.iter().map(line_text).collect();
        assert_eq!(texts, vec!["日本語", "テスト"]);
    }

    #[test]
    fn find_matches_is_case_insensitive_with_polish_and_wrapped_phrases() {
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Szukanie".to_string(),
            blocks: vec![
                Block::Paragraph(vec![Span::Text("Zażółć gęślą jaźń".to_string())]),
                Block::Paragraph(vec![Span::Text("Drugi akapit".to_string())]),
                Block::ListItem {
                    depth: 0,
                    marker: "•".to_string(),
                    spans: vec![Span::Text("Pierwsze słowo drugie".to_string())],
                },
            ],
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
        };

        // Width 10 wraps "Zażółć" / "gęślą jaźń" and "• Pierwsze" / "  słowo" / "  drugie".
        let layout = layout_page(&page, 10);

        // Case-insensitive Polish phrase wrapped across two lines.
        let hits = find_matches(&layout, "ZAŻÓŁĆ GĘŚLĄ");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].first_line, 0);
        assert_eq!(hits[0].spans.len(), 2);
        assert_eq!(hits[0].spans[0].line, 0);
        assert_eq!(hits[0].spans[1].line, 1);

        // Wrapped phrase inside a list item ignores continuation indent.
        let list_hits = find_matches(&layout, "pierwsze słowo");
        assert_eq!(list_hits.len(), 1);
        assert_eq!(list_hits[0].spans.len(), 2);
        let line0 = line_text(&layout.lines[list_hits[0].spans[0].line]);
        let line1 = line_text(&layout.lines[list_hits[0].spans[1].line]);
        assert_eq!(
            &line0[list_hits[0].spans[0].start_byte..list_hits[0].spans[0].end_byte],
            "Pierwsze"
        );
        assert_eq!(
            &line1[list_hits[0].spans[1].start_byte..list_hits[0].spans[1].end_byte],
            "słowo"
        );

        // Must NOT match across hard paragraph boundary.
        assert!(find_matches(&layout, "jaźń drugi").is_empty());
    }

    #[test]
    fn target_at_maps_display_columns_to_targets() {
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Click".to_string(),
            blocks: vec![Block::Paragraph(vec![
                Span::Text("Zobacz ".to_string()),
                Span::Link {
                    text: "link".to_string(),
                    url: Url::parse("https://example.com/a").unwrap(),
                },
                Span::Text(" tu".to_string()),
            ])],
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
        };

        let layout = layout_page(&page, 40);
        // "Zobacz " = cols 0..7 (no target), "link [1]" = cols 7..15 (target 0), " tu" = cols 15..18.
        assert_eq!(layout.target_at(0, 0), None);
        assert_eq!(layout.target_at(0, 6), None);
        assert_eq!(layout.target_at(0, 7), Some(0));
        assert_eq!(layout.target_at(0, 14), Some(0));
        assert_eq!(layout.target_at(0, 15), None);
        assert_eq!(layout.target_at(99, 0), None);
    }

    #[test]
    fn reserves_inline_image_rows_and_maps_clicks_to_image_target() {
        let img_url = Url::parse("https://example.com/photo.png").unwrap();
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Img".to_string(),
            blocks: vec![
                Block::Paragraph(vec![Span::Text("Wstęp".to_string())]),
                Block::Image {
                    alt: "Zdjęcie".to_string(),
                    url: img_url.clone(),
                },
            ],
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
        };

        let layout = layout_page_with_images(&page, 40, false, Language::En, |url| {
            (*url == img_url).then_some((12, 4))
        });
        assert_eq!(layout.images.len(), 1);
        assert_eq!(layout.images[0].start_line, 2);
        assert_eq!(layout.images[0].cols, 12);
        assert_eq!(layout.images[0].rows, 4);
        assert_eq!(layout.targets[0].line, 2);
        assert_eq!(line_text(&layout.lines[6]), "[image: Zdjęcie] [1]");

        // Clicks inside the reserved 12x4 image area hit target 0.
        assert_eq!(layout.target_at(2, 0), Some(0));
        assert_eq!(layout.target_at(5, 11), Some(0));
        assert_eq!(layout.target_at(5, 12), None);
        // Click on the caption line below also hits target 0.
        assert_eq!(layout.target_at(6, 2), Some(0));
    }

    #[test]
    fn lays_out_table_grid_with_alignment_colspan_wrapping_wide_chars_and_links() {
        use crate::engine::{Table, TableCell, TableRow};

        let link_url = Url::parse("https://example.com/polska").unwrap();
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Tabela".to_string(),
            blocks: vec![Block::Table(Table {
                caption: Some(vec![Span::Text("Zażółć 漢字".to_string())]),
                rows: vec![
                    TableRow {
                        is_header: true,
                        cells: vec![TableCell {
                            spans: vec![Span::Text("Nagłówek zbiorczy".to_string())],
                            is_header: true,
                            colspan: 2,
                        }],
                    },
                    TableRow {
                        is_header: true,
                        cells: vec![
                            TableCell {
                                spans: vec![Span::Text("Kraj".to_string())],
                                is_header: true,
                                colspan: 1,
                            },
                            TableCell {
                                spans: vec![Span::Text("Opis".to_string())],
                                is_header: true,
                                colspan: 1,
                            },
                        ],
                    },
                    TableRow {
                        is_header: false,
                        cells: vec![
                            TableCell {
                                spans: vec![Span::Link {
                                    text: "Polska".to_string(),
                                    url: link_url.clone(),
                                }],
                                is_header: false,
                                colspan: 1,
                            },
                            TableCell {
                                spans: vec![Span::Text("Długi opis z zawijaniem wierszy 漢字".to_string())],
                                is_header: false,
                                colspan: 1,
                            },
                        ],
                    },
                ],
            })],
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
        };

        let layout = layout_page(&page, 36);
        let texts: Vec<String> = layout.lines.iter().map(line_text).collect();

        // Every line must fit within terminal width 36.
        for line in &texts {
            assert!(
                line.width() <= 36,
                "line exceeds width 36 ({}): {line:?}",
                line.width()
            );
        }
        // Caption and box-drawing borders present, including colspan T-junction.
        assert_eq!(texts[0], "Zażółć 漢字");
        assert!(texts[1].starts_with('┌') && texts[1].ends_with('┐'));
        assert!(texts.iter().any(|l| l.contains('┬')));
        assert!(texts.iter().any(|l| l.contains('┼')));
        assert!(texts.last().unwrap().starts_with('└') && texts.last().unwrap().ends_with('┘'));

        // Link in cell is registered with valid line, works with mouse target_at and search.
        assert_eq!(layout.targets.len(), 1);
        let target = &layout.targets[0];
        assert_eq!(target.number, 1);
        assert_eq!(target.url, link_url);
        assert_ne!(target.line, usize::MAX);
        assert!(texts[target.line].contains("Polska"));
        assert!(
            texts[target.line].contains("[1]")
                || texts.get(target.line + 1).is_some_and(|l| l.contains("[1]"))
        );
        assert_eq!(layout.target_at(target.line, 2), Some(0));
        assert_eq!(layout.target_at(target.line, 0), None); // border char

        let matches = find_matches(&layout, "polska");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].first_line, target.line);
    }

    #[test]
    fn falls_back_to_vertical_table_layout_when_too_narrow_and_preserves_links() {
        use crate::engine::{Table, TableCell, TableRow};

        let url = Url::parse("https://example.com/item").unwrap();
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Wąska".to_string(),
            blocks: vec![Block::Table(Table {
                caption: None,
                rows: vec![
                    TableRow {
                        is_header: true,
                        cells: (1..=6)
                            .map(|i| TableCell {
                                spans: vec![Span::Text(format!("Kolumna{i}"))],
                                is_header: true,
                                colspan: 1,
                            })
                            .collect(),
                    },
                    TableRow {
                        is_header: false,
                        cells: vec![
                            TableCell {
                                spans: vec![Span::Link {
                                    text: "Pozycja".to_string(),
                                    url: url.clone(),
                                }],
                                is_header: false,
                                colspan: 1,
                            },
                            TableCell {
                                spans: vec![Span::Text("Wartość2".to_string())],
                                is_header: false,
                                colspan: 1,
                            },
                            TableCell {
                                spans: vec![Span::Text("Wartość3".to_string())],
                                is_header: false,
                                colspan: 1,
                            },
                            TableCell {
                                spans: vec![Span::Text("Wartość4".to_string())],
                                is_header: false,
                                colspan: 1,
                            },
                            TableCell {
                                spans: vec![Span::Text("Wartość5".to_string())],
                                is_header: false,
                                colspan: 1,
                            },
                            TableCell {
                                spans: vec![Span::Text("Wartość6".to_string())],
                                is_header: false,
                                colspan: 1,
                            },
                        ],
                    },
                ],
            })],
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: None,
        };

        // 6 columns cannot fit cleanly in 30 columns -> vertical card layout.
        let layout = layout_page(&page, 30);
        let texts: Vec<String> = layout.lines.iter().map(line_text).collect();
        for line in &texts {
            assert!(line.width() <= 30, "vertical line too wide: {line:?}");
        }
        assert!(texts.iter().all(|l| !l.contains('┌')));
        assert!(texts.iter().any(|l| l.contains("Kolumna1: Pozycja [1]")));
        assert!(texts.iter().any(|l| l.contains("Kolumna6: Wartość6")));
        assert_eq!(layout.targets.len(), 1);
        assert_ne!(layout.targets[0].line, usize::MAX);
    }
}
