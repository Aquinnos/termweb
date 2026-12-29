use std::sync::{Arc, mpsc};
use std::thread;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use url::Url;

use crate::engine::{Engine, Page};
use crate::layout::{PageLayout, Target, TargetKind, layout_page};
use crate::media::{MediaError, MediaKind};
use crate::net;
use crate::sanitize::sanitize_inline;
use crate::youtube;

const MAX_HISTORY: usize = 50;
const MAX_LINK_NUMBER_DIGITS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    EditingAddress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPlay {
    pub url: Url,
    pub kind: MediaKind,
}

struct LoadResult {
    request_id: u64,
    result: Result<Page, String>,
}

#[derive(Debug, Clone)]
struct HistoryEntry {
    page: Page,
    scroll: usize,
    selected_target: Option<usize>,
}

struct CachedLayout {
    page_id: u64,
    width: usize,
    layout: PageLayout,
}

pub struct App {
    static_engine: Arc<dyn Engine>,
    js_engine: Arc<dyn Engine>,
    tx: mpsc::Sender<LoadResult>,
    rx: mpsc::Receiver<LoadResult>,
    next_request_id: u64,
    active_request_id: Option<u64>,

    history: Vec<HistoryEntry>,
    history_index: Option<usize>,
    page_id: u64,
    cached_layout: Option<CachedLayout>,

    pub mode: Mode,
    pub js_mode: bool,
    pub address_bar: String,
    pub address_input: String,
    pub scroll: usize,
    pub viewport_height: usize,
    pub total_lines: usize,
    pub selected_target: Option<usize>,
    pub link_number_buf: String,
    pub loading: bool,
    pub status_message: String,
    pub should_quit: bool,
    pending_play: Option<PendingPlay>,
}

impl App {
    #[cfg(test)]
    pub fn new(engine: Arc<dyn Engine>) -> Self {
        Self::with_engines(Arc::clone(&engine), engine, false)
    }

    pub fn with_engines(
        static_engine: Arc<dyn Engine>,
        js_engine: Arc<dyn Engine>,
        js_mode: bool,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            static_engine,
            js_engine,
            tx,
            rx,
            next_request_id: 0,
            active_request_id: None,
            history: Vec::new(),
            history_index: None,
            page_id: 0,
            cached_layout: None,
            mode: Mode::Normal,
            js_mode,
            address_bar: String::new(),
            address_input: String::new(),
            scroll: 0,
            viewport_height: 1,
            total_lines: 0,
            selected_target: None,
            link_number_buf: String::new(),
            loading: false,
            status_message: "Gotowy. Wciśnij 'g' lub '/', aby wpisać adres, zapytanie lub :yt <fraza>."
                .to_string(),
            should_quit: false,
            pending_play: None,
        }
    }

    pub fn current_page(&self) -> Option<&Page> {
        self.history_index
            .and_then(|idx| self.history.get(idx))
            .map(|entry| &entry.page)
    }

    /// Computes or returns the cached layout for the current `(page_id, width)` pair.
    pub fn ensure_layout(&mut self, width: usize) -> Option<&PageLayout> {
        let effective_width = width.max(1);
        let page_id = self.page_id;
        let current_page = self.current_page()?;

        let cache_hit = self
            .cached_layout
            .as_ref()
            .is_some_and(|c| c.page_id == page_id && c.width == effective_width);

        if !cache_hit {
            let layout = layout_page(current_page, effective_width);
            self.cached_layout = Some(CachedLayout {
                page_id,
                width: effective_width,
                layout,
            });
        }

        self.cached_layout.as_ref().map(|c| &c.layout)
    }

    pub fn open_url(&mut self, url: Url) {
        if youtube::is_youtube_video_url(&url) {
            self.request_play(url, MediaKind::Video);
        } else {
            self.start_load(url);
        }
    }

    pub fn start_load(&mut self, url: Url) {
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        self.active_request_id = Some(request_id);
        self.loading = true;
        self.link_number_buf.clear();

        let display_url = sanitize_inline(url.as_str());
        self.address_bar = display_url.clone();
        self.status_message = format!("Ładowanie: {display_url}");

        let engine = if self.js_mode {
            Arc::clone(&self.js_engine)
        } else {
            Arc::clone(&self.static_engine)
        };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = engine.load(&url).map_err(|err| err.to_string());
            let _ = tx.send(LoadResult { request_id, result });
        });
    }

    pub fn toggle_js_mode(&mut self) {
        self.js_mode = !self.js_mode;
        if let Some(url) = self.current_page().map(|p| p.url.clone()) {
            self.start_load(url);
        } else {
            self.status_message = if self.js_mode {
                "Przełączono silnik na Firefox (JS).".to_string()
            } else {
                "Przełączono silnik na statyczny HTML.".to_string()
            };
        }
    }

    pub fn start_youtube_search(&mut self, query: String) {
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            self.status_message = "Błąd: Podaj frazę po :yt (np. :yt rust)".to_string();
            return;
        }

        self.next_request_id += 1;
        let request_id = self.next_request_id;
        self.active_request_id = Some(request_id);
        self.loading = true;
        self.link_number_buf.clear();

        let clean_query = sanitize_inline(&trimmed);
        self.address_bar = format!(":yt {clean_query}");
        self.status_message = format!("Szukanie na YouTube: {clean_query}");

        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = youtube::search(&trimmed)
                .map(|videos| youtube::build_results_page(&trimmed, &videos))
                .map_err(|err| err.to_string());
            let _ = tx.send(LoadResult { request_id, result });
        });
    }

    fn request_play(&mut self, url: Url, kind: MediaKind) {
        self.link_number_buf.clear();
        self.status_message = format!("Odtwarzanie: {}", sanitize_inline(url.as_str()));
        self.pending_play = Some(PendingPlay { url, kind });
    }

    pub fn take_pending_play(&mut self) -> Option<PendingPlay> {
        self.pending_play.take()
    }

    pub fn finish_play(&mut self, url: &Url, result: Result<(), MediaError>) {
        match result {
            Ok(()) => {
                self.status_message = format!(
                    "Zakończono odtwarzanie: {}",
                    sanitize_inline(url.as_str())
                );
            }
            Err(err) => {
                self.status_message =
                    format!("Błąd odtwarzania: {}", sanitize_inline(&err.to_string()));
            }
        }
    }

    /// Single entry point for opening any selectable target (link or image).
    pub fn open_target(&mut self, target: &Target) {
        match target.kind {
            TargetKind::Image => self.request_play(target.url.clone(), MediaKind::Image),
            TargetKind::Link => self.open_url(target.url.clone()),
        }
    }

    pub fn poll_loads(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            // Ignore late responses from superseded requests.
            if self.active_request_id != Some(msg.request_id) {
                continue;
            }

            self.loading = false;
            match msg.result {
                Ok(page) => {
                    self.push_history_page(page);
                }
                Err(err) => {
                    self.status_message = format!("Błąd: {}", sanitize_inline(&err));
                }
            }
        }
    }

    fn push_history_page(&mut self, page: Page) {
        if let Some(idx) = self.history_index {
            if let Some(current) = self.history.get_mut(idx) {
                current.scroll = self.scroll;
                current.selected_target = self.selected_target;
            }
            self.history.truncate(idx + 1);
        }

        let display_url = sanitize_inline(page.url.as_str());
        let display_title = sanitize_inline(&page.title);

        self.history.push(HistoryEntry {
            page,
            scroll: 0,
            selected_target: None,
        });

        if self.history.len() > MAX_HISTORY {
            self.history.remove(0);
        }

        self.history_index = Some(self.history.len() - 1);
        self.page_id = self.page_id.wrapping_add(1);
        self.cached_layout = None;
        self.scroll = 0;
        self.selected_target = None;
        self.link_number_buf.clear();
        self.address_bar = display_url;
        self.status_message = format!("Załadowano: {display_title}");
    }

    pub fn go_back(&mut self) {
        let Some(idx) = self.history_index else {
            self.status_message = "Brak wcześniejszej strony w historii.".to_string();
            return;
        };
        if idx == 0 {
            self.status_message = "Brak wcześniejszej strony w historii.".to_string();
            return;
        }

        self.save_current_position();
        self.active_request_id = None;
        self.loading = false;
        self.history_index = Some(idx - 1);
        self.restore_current_entry();
    }

    pub fn go_forward(&mut self) {
        let Some(idx) = self.history_index else {
            self.status_message = "Brak kolejnej strony w historii.".to_string();
            return;
        };
        if idx + 1 >= self.history.len() {
            self.status_message = "Brak kolejnej strony w historii.".to_string();
            return;
        }

        self.save_current_position();
        self.active_request_id = None;
        self.loading = false;
        self.history_index = Some(idx + 1);
        self.restore_current_entry();
    }

    fn save_current_position(&mut self) {
        if let Some(idx) = self.history_index
            && let Some(entry) = self.history.get_mut(idx)
        {
            entry.scroll = self.scroll;
            entry.selected_target = self.selected_target;
        }
    }

    fn restore_current_entry(&mut self) {
        let Some(idx) = self.history_index else {
            return;
        };
        let Some(entry) = self.history.get(idx) else {
            return;
        };

        self.page_id = self.page_id.wrapping_add(1);
        self.cached_layout = None;
        self.scroll = entry.scroll;
        self.selected_target = entry.selected_target;
        self.link_number_buf.clear();
        self.address_bar = sanitize_inline(entry.page.url.as_str());
        self.status_message = format!("Historia: {}", sanitize_inline(&entry.page.title));
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        match self.mode {
            Mode::Normal => self.handle_normal_key(key),
            Mode::EditingAddress => self.handle_editing_key(key),
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        let max_scroll = self.total_lines.saturating_sub(self.viewport_height);
        let page_step = self.viewport_height.saturating_sub(1).max(1);

        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('J') => self.toggle_js_mode(),
            KeyCode::Char('g') | KeyCode::Char('/') => {
                self.mode = Mode::EditingAddress;
                self.address_input = self.address_bar.clone();
                self.link_number_buf.clear();
                self.status_message = "Edycja adresu: Enter ładuje/szuka, Esc anuluje.".to_string();
            }
            KeyCode::Tab => self.select_next_target(),
            KeyCode::BackTab => self.select_prev_target(),
            KeyCode::Enter => self.activate_target(),
            KeyCode::Esc => {
                if !self.link_number_buf.is_empty() {
                    self.link_number_buf.clear();
                    self.status_message = "Wyczyszczono numer linku.".to_string();
                } else {
                    self.selected_target = None;
                }
            }
            KeyCode::Char(c) if c.is_ascii_digit() => {
                if self.link_number_buf.len() < MAX_LINK_NUMBER_DIGITS {
                    self.link_number_buf.push(c);
                    self.status_message =
                        format!("Numer linku: {} (Enter otwiera, Esc anuluje)", self.link_number_buf);
                }
            }
            KeyCode::Backspace => {
                if !self.link_number_buf.is_empty() {
                    self.link_number_buf.pop();
                    if self.link_number_buf.is_empty() {
                        self.status_message = "Wyczyszczono numer linku.".to_string();
                    } else {
                        self.status_message = format!(
                            "Numer linku: {} (Enter otwiera, Esc anuluje)",
                            self.link_number_buf
                        );
                    }
                } else {
                    self.go_back();
                }
            }
            KeyCode::Char('h') | KeyCode::Left => self.go_back(),
            KeyCode::Char('l') | KeyCode::Right => self.go_forward(),
            KeyCode::Char('j') | KeyCode::Down => {
                self.scroll = (self.scroll + 1).min(max_scroll);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.scroll = self.scroll.saturating_sub(1);
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.scroll = self.scroll.saturating_add(page_step).min(max_scroll);
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(page_step);
            }
            KeyCode::Home => {
                self.scroll = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = max_scroll;
            }
            _ => {}
        }
    }

    fn select_next_target(&mut self) {
        let Some(targets) = self.cached_layout.as_ref().map(|c| &c.layout.targets) else {
            self.status_message = "Brak linków na stronie.".to_string();
            return;
        };
        let count = targets.len();
        if count == 0 {
            self.status_message = "Brak linków na stronie.".to_string();
            return;
        }

        let next = match self.selected_target {
            Some(i) => (i + 1) % count,
            None => targets
                .iter()
                .position(|t| t.line != usize::MAX && t.line >= self.scroll)
                .unwrap_or(0),
        };
        self.focus_target(next);
    }

    fn select_prev_target(&mut self) {
        let Some(targets) = self.cached_layout.as_ref().map(|c| &c.layout.targets) else {
            self.status_message = "Brak linków na stronie.".to_string();
            return;
        };
        let count = targets.len();
        if count == 0 {
            self.status_message = "Brak linków na stronie.".to_string();
            return;
        }

        let viewport_bottom = self
            .scroll
            .saturating_add(self.viewport_height.saturating_sub(1));
        let prev = match self.selected_target {
            Some(0) => count - 1,
            Some(i) => i - 1,
            None => targets
                .iter()
                .rposition(|t| t.line != usize::MAX && t.line <= viewport_bottom)
                .unwrap_or(count - 1),
        };
        self.focus_target(prev);
    }

    fn focus_target(&mut self, idx: usize) {
        self.selected_target = Some(idx);
        self.link_number_buf.clear();

        let Some(target) = self
            .cached_layout
            .as_ref()
            .and_then(|c| c.layout.targets.get(idx))
            .cloned()
        else {
            return;
        };

        if target.line != usize::MAX {
            if target.line < self.scroll {
                self.scroll = target.line;
            } else if target.line >= self.scroll + self.viewport_height {
                self.scroll = target.line.saturating_sub(self.viewport_height.saturating_sub(1));
            }
        }

        let kind_label = match target.kind {
            TargetKind::Link => "Link",
            TargetKind::Image => "Obraz",
        };
        self.status_message = format!(
            "{kind_label} [{}]: {}",
            target.number,
            sanitize_inline(target.url.as_str())
        );
    }

    fn activate_target(&mut self) {
        if !self.link_number_buf.is_empty() {
            let raw = std::mem::take(&mut self.link_number_buf);
            let Ok(number) = raw.parse::<usize>() else {
                self.status_message = format!("Nieprawidłowy numer linku: {raw}");
                return;
            };
            let target = self
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.iter().find(|t| t.number == number))
                .cloned();
            match target {
                Some(t) => self.open_target(&t),
                None => {
                    self.status_message = format!("Brak linku o numerze {number}.");
                }
            }
            return;
        }

        if let Some(idx) = self.selected_target {
            let target = self
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.get(idx))
                .cloned();
            if let Some(t) = target {
                self.open_target(&t);
            }
        }
    }

    fn handle_editing_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.status_message = "Anulowano edycję adresu.".to_string();
            }
            KeyCode::Enter => {
                if let Some(query) = parse_yt_command(&self.address_input).map(str::to_owned) {
                    if query.is_empty() {
                        self.status_message =
                            "Błąd: Podaj frazę po :yt (np. :yt rust)".to_string();
                    } else {
                        self.mode = Mode::Normal;
                        self.start_youtube_search(query);
                    }
                } else {
                    match net::parse_address_or_search(&self.address_input) {
                        Ok(url) => {
                            self.mode = Mode::Normal;
                            self.open_url(url);
                        }
                        Err(err) => {
                            self.status_message =
                                format!("Błąd: {}", sanitize_inline(&err.to_string()));
                        }
                    }
                }
            }
            KeyCode::Backspace => {
                self.address_input.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.address_input.clear();
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.address_input.push(c);
            }
            _ => {}
        }
    }
}

fn parse_yt_command(input: &str) -> Option<&str> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix(":yt")?;
    if rest.is_empty() {
        Some("")
    } else if rest.chars().next().is_some_and(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Block, EngineError, Span};

    struct DummyEngine;
    impl Engine for DummyEngine {
        fn load(&self, url: &Url) -> Result<Page, EngineError> {
            Ok(Page {
                url: url.clone(),
                title: url.to_string(),
                blocks: vec![Block::Preformatted("ok".to_string())],
            })
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_page(url: &str, title: &str) -> Page {
        Page {
            url: Url::parse(url).unwrap(),
            title: title.to_string(),
            blocks: vec![
                Block::Paragraph(vec![Span::Link {
                    text: "Pierwszy".to_string(),
                    url: Url::parse("https://example.com/1").unwrap(),
                }]),
                Block::Preformatted("a\nb\nc\nd\ne".to_string()),
                Block::Image {
                    alt: "Obrazek".to_string(),
                    url: Url::parse("https://example.com/img.png").unwrap(),
                },
            ],
        }
    }

    #[test]
    fn late_response_does_not_overwrite_newer_page() {
        let mut app = App::new(Arc::new(DummyEngine));
        let url_old = Url::parse("https://old.example/").unwrap();
        let url_new = Url::parse("https://new.example/").unwrap();

        app.active_request_id = Some(2);
        app.loading = true;

        app.tx
            .send(LoadResult {
                request_id: 2,
                result: Ok(Page {
                    url: url_new.clone(),
                    title: "new".to_string(),
                    blocks: vec![Block::Preformatted("new body".to_string())],
                }),
            })
            .unwrap();
        app.tx
            .send(LoadResult {
                request_id: 1,
                result: Ok(Page {
                    url: url_old,
                    title: "old".to_string(),
                    blocks: vec![Block::Preformatted("old body".to_string())],
                }),
            })
            .unwrap();

        app.poll_loads();

        assert!(!app.loading);
        assert_eq!(app.current_page().unwrap().url, url_new);
        assert_eq!(app.current_page().unwrap().title, "new");
    }

    #[test]
    fn tab_and_shift_tab_select_targets_and_scroll_into_view() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.push_history_page(sample_page("https://example.com/", "Start"));
        app.viewport_height = 3;
        app.ensure_layout(40);

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target, Some(0));
        assert_eq!(app.scroll, 0);

        // Second target is the image below the preformatted block; viewport should scroll down.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target, Some(1));
        assert!(app.scroll > 0);

        // Shift+Tab wraps back to target 0 and scrolls up.
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.selected_target, Some(0));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn numeric_jump_and_image_target_handling() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.push_history_page(sample_page("https://example.com/", "Start"));
        app.ensure_layout(40);

        // Type '2' + Enter -> target #2 is an image, queues MediaKind::Image playback.
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.loading);
        assert_eq!(
            app.take_pending_play(),
            Some(PendingPlay {
                url: Url::parse("https://example.com/img.png").unwrap(),
                kind: MediaKind::Image,
            })
        );
        assert!(app.link_number_buf.is_empty());

        // Type '1' + Enter -> target #1 is a link, triggers load.
        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.loading);
        assert_eq!(app.address_bar, "https://example.com/1");
    }

    #[test]
    fn first_tab_and_shift_tab_start_from_current_viewport() {
        let page = Page {
            url: Url::parse("https://example.com/long").unwrap(),
            title: "Long".to_string(),
            blocks: vec![
                Block::Paragraph(vec![Span::Link {
                    text: "Link 1".to_string(),
                    url: Url::parse("https://example.com/1").unwrap(),
                }]),
                Block::Preformatted("1\n2\n3\n4".to_string()),
                Block::Paragraph(vec![Span::Link {
                    text: "Link 2".to_string(),
                    url: Url::parse("https://example.com/2").unwrap(),
                }]),
                Block::Preformatted("5\n6".to_string()),
                Block::Paragraph(vec![Span::Link {
                    text: "Link 3".to_string(),
                    url: Url::parse("https://example.com/3").unwrap(),
                }]),
                Block::Preformatted("7\n8\n9\n10".to_string()),
                Block::Paragraph(vec![Span::Link {
                    text: "Link 4".to_string(),
                    url: Url::parse("https://example.com/4").unwrap(),
                }]),
            ],
        };

        let mut app = App::new(Arc::new(DummyEngine));
        app.push_history_page(page);
        let layout = app.ensure_layout(40).unwrap();
        let line1 = layout.targets[1].line;
        let line2 = layout.targets[2].line;
        let line3 = layout.targets[3].line;
        assert!(line1 > 0 && line2 > line1 && line3 > line2);

        // Scroll past Link 1 so Link 2 and Link 3 are inside the viewport.
        app.scroll = line1;
        app.viewport_height = line2 - line1 + 1;
        app.selected_target = None;

        // First Tab picks Link 2 (first visible at/below scroll).
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target, Some(1));

        // Reset selection and press Shift+Tab -> picks Link 3 (last visible at/above bottom).
        app.selected_target = None;
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.selected_target, Some(2));

        // When scrolled past the last link, first Tab wraps to target 0.
        app.selected_target = None;
        app.scroll = line3 + 1;
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target, Some(0));
    }

    #[test]
    fn routes_youtube_videos_to_play_and_other_youtube_urls_to_load() {
        let mut app = App::new(Arc::new(DummyEngine));

        let video_url = Url::parse("https://youtu.be/dQw4w9WgXcQ").unwrap();
        app.open_url(video_url.clone());
        assert!(!app.loading);
        assert_eq!(
            app.take_pending_play(),
            Some(PendingPlay {
                url: video_url,
                kind: MediaKind::Video,
            })
        );

        let channel_url = Url::parse("https://www.youtube.com/@rustlang").unwrap();
        app.open_url(channel_url);
        assert!(app.loading);
        assert_eq!(app.take_pending_play(), None);
    }

    #[test]
    fn parses_yt_command_in_address_bar() {
        assert_eq!(parse_yt_command(":yt rust lang"), Some("rust lang"));
        assert_eq!(parse_yt_command("  :yt   rust  "), Some("rust"));
        assert_eq!(parse_yt_command(":yt"), Some(""));
        assert_eq!(parse_yt_command(":yt   "), Some(""));
        assert_eq!(parse_yt_command(":ytube foo"), None);
        assert_eq!(parse_yt_command("https://example.com"), None);
    }

    #[test]
    fn toggle_js_mode_switches_engine_and_reloads_current_page() {
        struct TaggedEngine(&'static str);
        impl Engine for TaggedEngine {
            fn load(&self, url: &Url) -> Result<Page, EngineError> {
                Ok(Page {
                    url: url.clone(),
                    title: self.0.to_string(),
                    blocks: vec![Block::Preformatted(self.0.to_string())],
                })
            }
        }

        let mut app = App::with_engines(
            Arc::new(TaggedEngine("static")),
            Arc::new(TaggedEngine("firefox")),
            false,
        );
        assert!(!app.js_mode);

        // Toggle with no page loaded yet: updates mode & status without starting a load.
        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.js_mode);
        assert!(!app.loading);
        assert!(app.status_message.contains("Firefox"));

        // Toggle back to static and push a page, then press J to reload with Firefox engine.
        app.handle_key(key(KeyCode::Char('J')));
        assert!(!app.js_mode);
        app.push_history_page(sample_page("https://example.com/", "Initial"));

        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.js_mode);
        assert!(app.loading);

        // Wait for background thread to deliver the Firefox-tagged page.
        let msg = app.rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        app.tx.send(msg).unwrap();
        app.poll_loads();
        assert!(!app.loading);
        assert_eq!(app.current_page().unwrap().title, "firefox");
    }

    #[test]
    fn history_back_and_forward_restore_scroll_and_cap_size() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.push_history_page(sample_page("https://example.com/a", "A"));
        app.scroll = 4;

        app.push_history_page(sample_page("https://example.com/b", "B"));
        app.scroll = 2;

        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.current_page().unwrap().title, "A");
        assert_eq!(app.scroll, 4);

        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.current_page().unwrap().title, "B");
        assert_eq!(app.scroll, 2);

        // Navigating to a new page after going back drops forward history.
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.current_page().unwrap().title, "A");
        app.push_history_page(sample_page("https://example.com/c", "C"));
        assert_eq!(app.history.len(), 2);
        assert_eq!(app.current_page().unwrap().title, "C");

        // Cap at MAX_HISTORY.
        for i in 0..60 {
            app.push_history_page(sample_page(
                &format!("https://example.com/{i}"),
                &format!("P{i}"),
            ));
        }
        assert_eq!(app.history.len(), MAX_HISTORY);
    }

    #[test]
    fn layout_cache_reuses_same_page_and_width_and_invalidates_on_change() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.push_history_page(sample_page("https://example.com/", "Cache"));

        let ptr1 = app.ensure_layout(40).unwrap() as *const PageLayout;
        let ptr2 = app.ensure_layout(40).unwrap() as *const PageLayout;
        assert_eq!(ptr1, ptr2);

        app.ensure_layout(20);
        assert_eq!(app.cached_layout.as_ref().unwrap().width, 20);
    }
}
