use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui_image::sliced::{SignedPosition, SlicedImage};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use url::Url;

use crate::app::{App, Mode};
use crate::layout::{LaidOutLine, SearchMatch, SegmentStyle, Target, TargetKind};
use crate::net::format_byte_size;
use crate::sanitize::sanitize_inline;

pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    app.hit_map.tab_bar_y = None;
    app.hit_map.tab_ranges.clear();

    let show_suggestions = app.mode == Mode::EditingAddress
        && !app.address_suggestions.is_empty()
        && frame.area().height >= 8;
    let suggestion_height = if show_suggestions {
        let max_rows = frame.area().height.saturating_sub(7).min(5) as usize;
        (app.address_suggestions.len().min(max_rows) as u16) + 2
    } else {
        0
    };

    let mut constraints = Vec::with_capacity(5);
    let has_tab_bar = app.tab_count() > 1;
    if has_tab_bar {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(3));
    if show_suggestions {
        constraints.push(Constraint::Length(suggestion_height));
    }
    constraints.push(Constraint::Min(1));
    constraints.push(Constraint::Length(1));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(frame.area());

    let mut idx = 0;
    if has_tab_bar {
        render_tab_bar(frame, app, chunks[idx]);
        idx += 1;
    }
    render_address_bar(frame, app, chunks[idx]);
    idx += 1;
    if show_suggestions {
        render_address_suggestions(frame, app, chunks[idx]);
        idx += 1;
    }
    render_content(frame, app, chunks[idx]);
    render_status_bar(frame, app, chunks[idx + 1]);
}

fn render_address_suggestions(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
    let inner_width = area.width.saturating_sub(2) as usize;
    let max_rows = area.height.saturating_sub(2) as usize;

    let lines: Vec<Line<'static>> = app
        .address_suggestions
        .iter()
        .take(max_rows)
        .enumerate()
        .map(|(idx, item)| {
            let tag = if item.is_bookmark { "[Z]" } else { "[H]" };
            let raw = if item.title.is_empty() || item.title == item.url {
                format!("{tag} {}", sanitize_inline(&item.url))
            } else {
                format!(
                    "{tag} {} — {}",
                    sanitize_inline(&item.url),
                    sanitize_inline(&item.title)
                )
            };
            let fitted = truncate_for_width(&raw, inner_width);
            let style = if app.suggestion_index == Some(idx) {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Cyan)
            };
            Line::from(Span::styled(fitted, style))
        })
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Podpowiedzi [Tab / Shift+Tab] ")
        .border_style(Style::default().fg(Color::DarkGray));
    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}

fn render_tab_bar(frame: &mut Frame<'_>, app: &mut App, area: ratatui::layout::Rect) {
    let tabs = app.tab_summaries();
    let mut spans = Vec::with_capacity(tabs.len() * 2);
    app.hit_map.tab_bar_y = Some(area.y);
    let mut x = area.x;
    let right_edge = area.x.saturating_add(area.width);

    for (idx, tab) in tabs.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" ", Style::default().bg(Color::DarkGray)));
            x = x.saturating_add(1);
        }
        let clean_title = sanitize_inline(&tab.title);
        let short_title = truncate_for_width(&clean_title, 20);
        let loading_mark = if tab.loading { "*" } else { "" };
        let js_mark = if tab.js_mode { " [JS]" } else { "" };
        let label = format!(" {}: {short_title}{js_mark}{loading_mark} ", idx + 1);
        let label_w = label.width() as u16;
        let start_x = x;
        let end_x = x.saturating_add(label_w).min(right_edge);
        if start_x < end_x {
            app.hit_map.tab_ranges.push((start_x, end_x, idx));
        }
        x = x.saturating_add(label_w);

        let style = if tab.active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White).bg(Color::DarkGray)
        };
        spans.push(Span::styled(label, style));
    }

    let widget = Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::DarkGray));
    frame.render_widget(widget, area);
}

fn render_address_bar(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
    let inner_width = area.width.saturating_sub(2) as usize;

    if app.mode == Mode::EditingField
        && let Some(edit) = &app.field_edit
    {
        let label = sanitize_inline(&edit.label);
        let title = if edit.is_password {
            if label.is_empty() {
                " Hasło [Enter: zatwierdź | Esc: anuluj] ".to_string()
            } else {
                format!(" Hasło ({label}) [Enter: zatwierdź | Esc: anuluj] ")
            }
        } else if label.is_empty() {
            " Pole [Enter: zatwierdź | Esc: anuluj] ".to_string()
        } else {
            format!(" Pole ({label}) [Enter: zatwierdź | Esc: anuluj] ")
        };

        let border_style = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(border_style);

        // Passwords are only ever displayed as asterisks, never plaintext.
        let display = if edit.is_password {
            "*".repeat(edit.value.chars().count())
        } else {
            sanitize_inline(&edit.value)
        };
        let (visible_text, cursor_col) = window_around_cursor(&display, edit.cursor, inner_width);

        let widget = Paragraph::new(visible_text.as_str()).block(block);
        frame.render_widget(widget, area);

        if area.width > 2 && area.height >= 2 {
            let cursor_offset = cursor_col.min(inner_width.saturating_sub(1)) as u16;
            frame.set_cursor_position(Position::new(area.x + 1 + cursor_offset, area.y + 1));
        }
        return;
    }

    if app.mode == Mode::Searching {
        let border_style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Szukaj na stronie [Enter: szukaj | Esc: zakończ] ")
            .border_style(border_style);

        let clean = sanitize_inline(&app.search_input);
        let (visible_text, cursor_col) = window_around_cursor(&clean, app.search_cursor, inner_width);

        let widget = Paragraph::new(visible_text.as_str()).block(block);
        frame.render_widget(widget, area);

        if area.width > 2 && area.height >= 2 {
            let cursor_offset = cursor_col.min(inner_width.saturating_sub(1)) as u16;
            frame.set_cursor_position(Position::new(area.x + 1 + cursor_offset, area.y + 1));
        }
        return;
    }

    let is_editing = app.mode == Mode::EditingAddress;
    let title = if is_editing {
        " Adres, zapytanie lub :yt <fraza> [Tab: uzupełnij | Enter: otwórz | Esc: anuluj] "
    } else {
        " Adres [g lub /: edytuj] "
    };

    let border_style = if is_editing {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);

    let (visible_text, cursor_col) = if is_editing {
        let clean = sanitize_inline(&app.address_input);
        window_around_cursor(&clean, app.address_cursor, inner_width)
    } else {
        let clean = sanitize_inline(app.address_bar());
        (truncate_for_width(&clean, inner_width), 0)
    };

    let widget = Paragraph::new(visible_text.as_str()).block(block);
    frame.render_widget(widget, area);

    if is_editing && area.width > 2 && area.height >= 2 {
        let cursor_offset = cursor_col.min(inner_width.saturating_sub(1)) as u16;
        frame.set_cursor_position(Position::new(area.x + 1 + cursor_offset, area.y + 1));
    }
}

fn render_content(frame: &mut Frame<'_>, app: &mut App, area: ratatui::layout::Rect) {
    let inner_width = area.width.saturating_sub(2) as usize;
    let inner_height = area.height.saturating_sub(2) as usize;
    app.viewport_height = inner_height.max(1);
    app.hit_map.content_x = area.x.saturating_add(1);
    app.hit_map.content_y = area.y.saturating_add(1);
    app.hit_map.content_width = area.width.saturating_sub(2);
    app.hit_map.content_height = area.height.saturating_sub(2);

    let title = match app.current_page() {
        Some(page) => {
            let clean_title = sanitize_inline(&page.title);
            if clean_title.is_empty() {
                " termweb ".to_string()
            } else {
                format!(" {clean_title} ")
            }
        }
        None => " termweb ".to_string(),
    };

    let selected = app.selected_target();
    let viewport_height = app.viewport_height;
    let current_scroll = app.scroll();

    let _ = app.ensure_layout(inner_width);
    let mut visible_images: Vec<(Url, usize)> = Vec::new();
    let mut effective_scroll = 0usize;
    let visible: Vec<Line<'static>> = if let Some(layout) = app.current_layout() {
        let total = layout.lines.len();
        let max_scroll = total.saturating_sub(viewport_height);
        let scroll = current_scroll.min(max_scroll);
        effective_scroll = scroll;
        let search_matches = app.search_matches();
        let active_match = app.active_search_match();

        let view_end = scroll.saturating_add(viewport_height);
        for img in &layout.images {
            if img.rows > 0
                && img.start_line < view_end
                && img.start_line.saturating_add(img.rows as usize) > scroll
            {
                visible_images.push((img.url.clone(), img.start_line));
            }
        }

        let rendered: Vec<Line<'static>> = layout
            .lines
            .iter()
            .enumerate()
            .skip(scroll)
            .take(viewport_height)
            .map(|(line_idx, line)| {
                render_line_spans(
                    line,
                    line_idx,
                    &layout.targets,
                    selected,
                    search_matches,
                    active_match,
                )
            })
            .collect();

        app.set_layout_metrics(total, scroll);
        rendered
    } else {
        app.set_layout_metrics(1, 0);
        let hint = if app.loading() {
            "Ładowanie strony..."
        } else {
            "Wciśnij 'g' lub '/', aby wpisać adres URL, zapytanie lub :yt <fraza>. 'B' otwiera zakładki. 'q' kończy program."
        };
        vec![Line::from(hint)]
    };

    let widget = Paragraph::new(visible).block(Block::default().borders(Borders::ALL).title(title));
    frame.render_widget(widget, area);

    let max_cols = inner_width.min(u16::MAX as usize) as u16;
    app.request_visible_images(effective_scroll, viewport_height, max_cols);

    if app.images_enabled() && inner_width > 0 && inner_height > 0 && !visible_images.is_empty() {
        let content_inner = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
        for (url, start_line) in visible_images {
            let rel_y = (start_line as isize)
                .saturating_sub(effective_scroll as isize)
                .clamp(i16::MIN as isize, i16::MAX as isize) as i16;
            if let Some(sliced) = app.image_protocol_for(&url, max_cols) {
                frame.render_widget(
                    SlicedImage::new(sliced, SignedPosition::from((0i16, rel_y))),
                    content_inner,
                );
            }
        }
    }
}

fn render_line_spans(
    line: &LaidOutLine,
    line_idx: usize,
    targets: &[Target],
    selected_target: Option<usize>,
    search_matches: &[SearchMatch],
    active_match: Option<usize>,
) -> Line<'static> {
    let mut line_hits: Vec<(usize, usize, bool)> = Vec::new();
    for (match_idx, m) in search_matches.iter().enumerate() {
        let is_active = active_match == Some(match_idx);
        for span in &m.spans {
            if span.line == line_idx && span.start_byte < span.end_byte {
                line_hits.push((span.start_byte, span.end_byte, is_active));
            }
        }
    }

    if line_hits.is_empty() {
        let spans: Vec<Span<'static>> = line
            .segments
            .iter()
            .map(|seg| {
                let style = segment_style(
                    seg.style,
                    seg.target_index,
                    selected_target,
                    seg.target_index
                        .and_then(|idx| targets.get(idx))
                        .map(|t| t.kind),
                );
                Span::styled(seg.text.clone(), style)
            })
            .collect();
        return Line::from(spans);
    }

    line_hits.sort_by_key(|&(start, _, _)| start);

    let active_hit_style = Style::default()
        .fg(Color::Black)
        .bg(Color::LightGreen)
        .add_modifier(Modifier::BOLD);
    let other_hit_style = Style::default().fg(Color::Black).bg(Color::Cyan);

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut seg_start = 0usize;

    for seg in &line.segments {
        let seg_end = seg_start + seg.text.len();
        let base_style = segment_style(
            seg.style,
            seg.target_index,
            selected_target,
            seg.target_index
                .and_then(|idx| targets.get(idx))
                .map(|t| t.kind),
        );

        let mut cursor = seg_start;
        for &(hit_start, hit_end, is_active) in &line_hits {
            if hit_end <= seg_start || hit_start >= seg_end {
                continue;
            }
            let overlap_start = hit_start.max(cursor);
            let overlap_end = hit_end.min(seg_end);
            if overlap_start >= overlap_end {
                continue;
            }
            if overlap_start > cursor {
                spans.push(Span::styled(
                    seg.text[cursor - seg_start..overlap_start - seg_start].to_string(),
                    base_style,
                ));
            }
            let hit_style = if is_active {
                active_hit_style
            } else {
                other_hit_style
            };
            spans.push(Span::styled(
                seg.text[overlap_start - seg_start..overlap_end - seg_start].to_string(),
                hit_style,
            ));
            cursor = overlap_end;
        }

        if cursor < seg_end {
            spans.push(Span::styled(
                seg.text[cursor - seg_start..].to_string(),
                base_style,
            ));
        }

        seg_start = seg_end;
    }

    Line::from(spans)
}

fn segment_style(
    base: SegmentStyle,
    target_index: Option<usize>,
    selected_target: Option<usize>,
    target_kind: Option<TargetKind>,
) -> Style {
    if target_index.is_some() && target_index == selected_target {
        return Style::default()
            .fg(Color::Black)
            .bg(Color::Yellow)
            .add_modifier(Modifier::BOLD);
    }

    let mut style = match base {
        SegmentStyle::Normal => Style::default(),
        SegmentStyle::Heading(1) => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        SegmentStyle::Heading(_) => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        SegmentStyle::Preformatted => Style::default().fg(Color::Gray),
        SegmentStyle::Rule | SegmentStyle::TableBorder => Style::default().fg(Color::DarkGray),
        SegmentStyle::TableHeader => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    };

    if let Some(kind) = target_kind {
        style = match kind {
            TargetKind::Link => style.fg(Color::Cyan).add_modifier(Modifier::UNDERLINED),
            TargetKind::Image => style.fg(Color::Magenta),
            TargetKind::Field { .. } => style.fg(Color::LightGreen),
            TargetKind::Clickable => style.fg(Color::LightCyan).add_modifier(Modifier::BOLD),
        };
    }

    style
}

fn render_status_bar(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
    let text = format_status_bar_line(app, area.width as usize);
    let widget = Paragraph::new(text).style(Style::default().fg(Color::Black).bg(Color::Gray));
    frame.render_widget(widget, area);
}

fn format_status_bar_line(app: &App, max_width: usize) -> String {
    let status = sanitize_inline(&app.status_message);
    let engine_badge = if app.js_mode() { "[JS]" } else { "[HTML]" };
    let reader_badge = if app.reader_mode() { " [TREŚĆ]" } else { "" };
    let images_badge = if app.images_supported() {
        if app.images_enabled() {
            " [OBR]"
        } else {
            " [OBR OFF]"
        }
    } else {
        ""
    };
    let mouse_badge = if app.mouse_capture { "" } else { " [MYSZ OFF]" };
    let loading_badge = if app.loading() { " [..]" } else { "" };
    let download_badge = match app.active_download_info() {
        Some((_name, downloaded, Some(total))) => format!(
            " [POB {}/{} | X anuluj]",
            format_byte_size(downloaded),
            format_byte_size(total)
        ),
        Some((_name, downloaded, None)) => {
            format!(" [POB {} | X anuluj]", format_byte_size(downloaded))
        }
        None => String::new(),
    };
    let left = format!(
        "{engine_badge}{reader_badge}{images_badge}{mouse_badge}{loading_badge}{download_badge} {status}"
    );
    let right = " | ? pomoc | q wyjście";

    if max_width == 0 {
        return String::new();
    }

    let right_w = right.width();
    if max_width <= right_w + 4 {
        return truncate_for_width(&left, max_width);
    }

    let left_budget = max_width - right_w;
    let left_fit = truncate_for_width(&left, left_budget);
    let pad = left_budget.saturating_sub(left_fit.width());
    format!("{left_fit}{}{right}", " ".repeat(pad))
}

fn truncate_for_width(text: &str, max_width: usize) -> String {
    if max_width == 0 || text.width() <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > max_width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

/// Returns the visible slice of `text` fitting within `max_width` columns so that
/// `cursor_char` stays visible, along with the cursor's display column offset.
fn window_around_cursor(text: &str, cursor_char: usize, max_width: usize) -> (String, usize) {
    if max_width == 0 {
        return (String::new(), 0);
    }

    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor_char.min(chars.len());

    // Prefix display widths: widths[i] = total display width of chars[0..i].
    let mut widths = Vec::with_capacity(chars.len() + 1);
    widths.push(0usize);
    for &ch in &chars {
        let w = ch.width().unwrap_or(0);
        widths.push(widths.last().unwrap() + w);
    }

    let cursor_x = widths[cursor];
    // Reserve 1 column for cursor when cursor is at the end of a long line.
    let window_start_x = if cursor_x >= max_width {
        cursor_x.saturating_sub(max_width.saturating_sub(1))
    } else {
        0
    };

    let start_idx = widths
        .iter()
        .position(|&x| x >= window_start_x)
        .unwrap_or(cursor);

    let mut out = String::new();
    let mut used = 0;
    for &ch in &chars[start_idx..] {
        let w = ch.width().unwrap_or(0);
        if used + w > max_width {
            break;
        }
        out.push(ch);
        used += w;
    }

    let cursor_col = widths[cursor].saturating_sub(widths[start_idx]);
    (out, cursor_col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_around_cursor_keeps_cursor_in_bounds() {
        let (vis, col) = window_around_cursor("abcdefghij", 2, 5);
        assert_eq!(vis, "abcde");
        assert_eq!(col, 2);

        let (vis, col) = window_around_cursor("abcdefghij", 10, 5);
        assert_eq!(vis, "ghij");
        assert_eq!(col, 4);

        let (vis, col) = window_around_cursor("zażółć", 3, 10);
        assert_eq!(vis, "zażółć");
        assert_eq!(col, 3);
    }

    #[test]
    fn status_bar_fits_in_80_columns() {
        use std::sync::Arc;
        use url::Url;
        use crate::engine::{Engine, EngineError, Page};

        struct Dummy;
        impl Engine for Dummy {
            fn load(&self, _url: &Url) -> Result<Page, EngineError> {
                unreachable!()
            }
        }

        let app = App::new(Arc::new(Dummy));
        let line = format_status_bar_line(&app, 80);
        assert!(line.width() <= 80, "status bar width {} > 80", line.width());
        assert!(line.contains("? pomoc"));
        assert!(line.contains("q wyjście"));
    }
}
