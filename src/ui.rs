use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Mode};
use crate::layout::{SegmentStyle, TargetKind};
use crate::sanitize::sanitize_inline;

pub fn render(frame: &mut Frame<'_>, app: &mut App) {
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

fn render_address_bar(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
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

    let text = if is_editing {
        sanitize_inline(&app.address_input)
    } else {
        sanitize_inline(&app.address_bar)
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);

    let inner_width = area.width.saturating_sub(2) as usize;
    let visible_text = tail_for_width(&text, inner_width);

    let widget = Paragraph::new(visible_text.as_str()).block(block);
    frame.render_widget(widget, area);

    if is_editing && area.width > 2 && area.height >= 2 {
        let cursor_offset = visible_text.width().min(inner_width.saturating_sub(1)) as u16;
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

    let selected = app.selected_target;
    let viewport_height = app.viewport_height;
    let current_scroll = app.scroll;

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

        app.total_lines = total;
        app.scroll = scroll;
        rendered
    } else {
        app.total_lines = 1;
        app.scroll = 0;
        let hint = if app.loading {
            "Ładowanie strony..."
        } else {
            "Wciśnij 'g' lub '/', aby wpisać adres URL, zapytanie lub :yt <fraza>. 'q' kończy program."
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
        };
    }

    style
}

fn render_status_bar(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
    let status = sanitize_inline(&app.status_message);
    let engine_badge = if app.js_mode {
        "[Firefox JS]"
    } else {
        "[HTML]"
    };
    let loading_badge = if app.loading { " [ŁADOWANIE]" } else { "" };
    let text = format!(
        "{engine_badge}{loading_badge} {status}  |  g// adres | J tryb JS | Tab/S-Tab link | Enter/nr otwórz | h/l historia | j/k przewijanie | q wyjście"
    );

    let widget = Paragraph::new(text).style(Style::default().fg(Color::Black).bg(Color::Gray));
    frame.render_widget(widget, area);
}

/// Returns the trailing slice of `text` that fits within `max_width` terminal columns.
fn tail_for_width(text: &str, max_width: usize) -> String {
    if max_width == 0 || text.width() <= max_width {
        return text.to_string();
    }

    let mut acc = Vec::new();
    let mut used = 0;
    for ch in text.chars().rev() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > max_width {
            break;
        }
        acc.push(ch);
        used += w;
    }
    acc.into_iter().rev().collect()
}
