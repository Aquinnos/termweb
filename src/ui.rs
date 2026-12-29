use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Mode};
use crate::layout::{SegmentStyle, TargetKind};
use crate::sanitize::sanitize_inline;

pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    if app.tab_count() > 1 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(3),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(frame.area());

        render_tab_bar(frame, app, chunks[0]);
        render_address_bar(frame, app, chunks[1]);
        render_content(frame, app, chunks[2]);
        render_status_bar(frame, app, chunks[3]);
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(frame.area());

        render_address_bar(frame, app, chunks[0]);
        render_content(frame, app, chunks[1]);
        render_status_bar(frame, app, chunks[2]);
    }
}

fn render_tab_bar(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
    let tabs = app.tab_summaries();
    let mut spans = Vec::with_capacity(tabs.len() * 2);

    for (idx, tab) in tabs.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" ", Style::default().bg(Color::DarkGray)));
        }
        let clean_title = sanitize_inline(&tab.title);
        let short_title = truncate_for_width(&clean_title, 20);
        let loading_mark = if tab.loading { "*" } else { "" };
        let js_mark = if tab.js_mode { " [JS]" } else { "" };
        let label = format!(" {}: {short_title}{js_mark}{loading_mark} ", idx + 1);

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

    let is_editing = app.mode == Mode::EditingAddress;
    let title = if is_editing {
        " Adres, zapytanie lub :yt <fraza> [Enter: otwórz | Esc: anuluj] "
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

    let visible: Vec<Line<'static>> = if let Some(layout) = app.ensure_layout(inner_width) {
        let total = layout.lines.len();
        let max_scroll = total.saturating_sub(viewport_height);
        let scroll = current_scroll.min(max_scroll);

        let rendered: Vec<Line<'static>> = layout
            .lines
            .iter()
            .skip(scroll)
            .take(viewport_height)
            .map(|line| {
                let spans: Vec<Span<'static>> = line
                    .segments
                    .iter()
                    .map(|seg| {
                        let style = segment_style(
                            seg.style,
                            seg.target_index,
                            selected,
                            seg.target_index
                                .and_then(|idx| layout.targets.get(idx))
                                .map(|t| t.kind),
                        );
                        Span::styled(seg.text.clone(), style)
                    })
                    .collect();
                Line::from(spans)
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
        SegmentStyle::Rule => Style::default().fg(Color::DarkGray),
    };

    if let Some(kind) = target_kind {
        style = match kind {
            TargetKind::Link => style.fg(Color::Cyan).add_modifier(Modifier::UNDERLINED),
            TargetKind::Image => style.fg(Color::Magenta),
            TargetKind::Field { .. } => style.fg(Color::LightGreen),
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
    let loading_badge = if app.loading() { " [..]" } else { "" };
    let left = format!("{engine_badge}{loading_badge} {status}");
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
