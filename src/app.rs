use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui_image::picker::Picker;
use ratatui_image::sliced::SlicedProtocol;
use url::Url;

use crate::engine::{
    Block, Engine, EngineError, Field, FieldKind, Form, FormEnctype, FormError, FormMethod,
    JsAction, JsInteractionOutcome, Page, SelectOption, Span, build_form_request,
};
use crate::i18n::{self, Language};
use crate::images::{ImageManager, ImageMode, ImageToggleError, VIEWPORT_MARGIN_LINES};
use crate::layout::{
    PageLayout, SearchMatch, Target, TargetKind, find_matches, layout_page_with_images,
};
use crate::media::{self, MediaError, MediaKind, TermEnv, VideoMode};
use crate::net::{self, DownloadOffer, HttpClient, MAX_DOWNLOAD_BYTES, NetError};
use crate::sanitize::sanitize_inline;
use crate::settings::{self, SETTINGS_PAGE_URL, Settings, SettingsError};
use crate::storage::{
    self, BOOKMARKS_PAGE_URL, Bookmark, HISTORY_PAGE_URL, HistoryRecord, StorageError,
};
use crate::youtube::{self, Video, YoutubeError};

const MAX_HISTORY: usize = 50;
const MAX_LINK_NUMBER_DIGITS: usize = 6;
const MOUSE_SCROLL_LINES: usize = 3;
const MAX_ADDRESS_SUGGESTIONS: usize = 5;
const HELP_PAGE_URL: &str = "termweb://help";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    EditingAddress,
    EditingField,
    Searching,
    Confirming,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressSuggestion {
    pub is_bookmark: bool,
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone)]
enum ConfirmAction {
    ClearHistory,
    Download(DownloadOffer),
}

pub struct ActiveDownload {
    id: u64,
    pub filename: String,
    pub downloaded: u64,
    pub total: Option<u64>,
    cancel: Arc<AtomicBool>,
}

enum DownloadEvent {
    ProbeReady(Result<DownloadOffer, NetError>),
    Progress {
        id: u64,
        downloaded: u64,
        total: Option<u64>,
    },
    Finished {
        id: u64,
        path: PathBuf,
        bytes: u64,
    },
    Cancelled {
        id: u64,
        filename: String,
    },
    Failed {
        id: u64,
        error: NetError,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOverrides {
    pub video_mode: Option<VideoMode>,
    pub image_mode: Option<ImageMode>,
    pub js_mode: bool,
}

/// Screen coordinates recorded during rendering for mouse click hit-testing.
#[derive(Debug, Clone, Default)]
pub struct UiHitMap {
    pub tab_bar_y: Option<u16>,
    pub tab_ranges: Vec<(u16, u16, usize)>,
    pub content_x: u16,
    pub content_y: u16,
    pub content_width: u16,
    pub content_height: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEdit {
    pub form: usize,
    pub field: usize,
    pub label: String,
    pub value: String,
    pub cursor: usize,
    pub is_password: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPlay {
    pub url: Url,
    pub kind: MediaKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabSummary {
    pub title: String,
    pub active: bool,
    pub loading: bool,
    pub js_mode: bool,
}

enum LoadOutcome {
    Page(Page),
    YoutubeResults {
        query: String,
        videos: Vec<Video>,
    },
    JsUpdated {
        page: Page,
        was_submit: bool,
        had_password: bool,
    },
    JsStale {
        page: Page,
        reason: String,
    },
    Download(DownloadOffer),
    EngineError(EngineError),
    YoutubeError(YoutubeError),
}

struct LoadResult {
    tab_id: u64,
    request_id: u64,
    replace_current: bool,
    from_post: bool,
    outcome: LoadOutcome,
}

#[derive(Debug, Clone)]
struct HistoryEntry {
    page: Page,
    scroll: usize,
    selected_target: Option<usize>,
    from_post: bool,
}

struct CachedLayout {
    page_id: u64,
    width: usize,
    reader_mode: bool,
    image_layout_gen: u64,
    language: Language,
    layout: PageLayout,
}

struct Tab {
    id: u64,
    active_request_id: Option<u64>,
    history: Vec<HistoryEntry>,
    history_index: Option<usize>,
    page_id: u64,
    cached_layout: Option<CachedLayout>,
    js_mode: bool,
    reader_mode: bool,
    search_query: Option<String>,
    search_matches: Vec<SearchMatch>,
    search_match_index: Option<usize>,
    search_cache_key: Option<(u64, usize, bool, u64)>,
    address_bar: String,
    scroll: usize,
    total_lines: usize,
    selected_target: Option<usize>,
    loading: bool,
}

impl Tab {
    fn new(id: u64, js_mode: bool) -> Self {
        Self {
            id,
            active_request_id: None,
            history: Vec::new(),
            history_index: None,
            page_id: 0,
            cached_layout: None,
            js_mode,
            reader_mode: false,
            search_query: None,
            search_matches: Vec::new(),
            search_match_index: None,
            search_cache_key: None,
            address_bar: String::new(),
            scroll: 0,
            total_lines: 0,
            selected_target: None,
            loading: false,
        }
    }

    fn current_page(&self) -> Option<&Page> {
        self.history_index
            .and_then(|idx| self.history.get(idx))
            .map(|entry| &entry.page)
    }

    fn current_page_mut(&mut self) -> Option<&mut Page> {
        self.history_index
            .and_then(|idx| self.history.get_mut(idx))
            .map(|entry| &mut entry.page)
    }

    fn current_is_from_post(&self) -> bool {
        self.history_index
            .and_then(|idx| self.history.get(idx))
            .is_some_and(|entry| entry.from_post)
    }

    fn invalidate_layout(&mut self) {
        self.page_id = self.page_id.wrapping_add(1);
        self.cached_layout = None;
        self.search_cache_key = None;
    }

    fn clear_search_state(&mut self) {
        self.search_query = None;
        self.search_matches.clear();
        self.search_match_index = None;
        self.search_cache_key = None;
    }

    fn sync_address_bar_to_current_page(&mut self) {
        self.address_bar = self
            .current_page()
            .map(|p| sanitize_inline(p.url.as_str()))
            .unwrap_or_default();
    }

    fn save_current_position(&mut self) {
        if let Some(idx) = self.history_index
            && let Some(entry) = self.history.get_mut(idx)
        {
            entry.scroll = self.scroll;
            entry.selected_target = self.selected_target;
        }
    }

    fn push_history_page(&mut self, page: Page) -> String {
        self.push_history_page_with_post(page, false)
    }

    fn push_history_page_with_post(&mut self, page: Page, from_post: bool) -> String {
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
            from_post,
        });

        if self.history.len() > MAX_HISTORY {
            self.history.remove(0);
        }

        self.history_index = Some(self.history.len() - 1);
        self.invalidate_layout();
        self.clear_search_state();
        self.scroll = 0;
        self.selected_target = None;
        self.address_bar = display_url;
        display_title
    }

    fn replace_current_page(&mut self, page: Page) -> String {
        let Some(idx) = self.history_index else {
            return self.push_history_page(page);
        };
        let display_url = sanitize_inline(page.url.as_str());
        let display_title = sanitize_inline(&page.title);

        if let Some(entry) = self.history.get_mut(idx) {
            entry.page = page;
            entry.scroll = 0;
            entry.selected_target = None;
        }
        self.invalidate_layout();
        self.clear_search_state();
        self.scroll = 0;
        self.selected_target = None;
        self.address_bar = display_url;
        display_title
    }

    fn replace_current_page_preserving_scroll(&mut self, page: Page) -> String {
        let Some(idx) = self.history_index else {
            return self.push_history_page(page);
        };
        let display_url = sanitize_inline(page.url.as_str());
        let display_title = sanitize_inline(&page.title);

        if let Some(entry) = self.history.get_mut(idx) {
            entry.page = page;
            entry.scroll = self.scroll;
            entry.selected_target = None;
        }
        self.invalidate_layout();
        self.clear_search_state();
        self.selected_target = None;
        self.address_bar = display_url;
        display_title
    }

    fn restore_current_entry(&mut self) -> Option<(String, bool)> {
        let idx = self.history_index?;
        let entry = self.history.get(idx)?;
        let title = sanitize_inline(&entry.page.title);
        let from_post = entry.from_post;
        let scroll = entry.scroll;
        let selected_target = entry.selected_target;
        let address_bar = sanitize_inline(entry.page.url.as_str());

        self.invalidate_layout();
        self.clear_search_state();
        self.scroll = scroll;
        self.selected_target = selected_target;
        self.address_bar = address_bar;
        Some((title, from_post))
    }

    fn ensure_layout(
        &mut self,
        width: usize,
        image_layout_gen: u64,
        language: Language,
        image_manager: &ImageManager,
    ) -> Option<&PageLayout> {
        let effective_width = width.max(1);
        let page_id = self.page_id;
        let reader_mode = self.reader_mode;
        let current_page = self.current_page()?;

        let cache_hit = self.cached_layout.as_ref().is_some_and(|c| {
            c.page_id == page_id
                && c.width == effective_width
                && c.reader_mode == reader_mode
                && c.image_layout_gen == image_layout_gen
                && c.language == language
        });

        if !cache_hit {
            let max_cols = effective_width.min(u16::MAX as usize) as u16;
            let layout =
                layout_page_with_images(current_page, effective_width, reader_mode, language, |url| {
                    image_manager.cell_size_for(url, max_cols)
                });
            self.cached_layout = Some(CachedLayout {
                page_id,
                width: effective_width,
                reader_mode,
                image_layout_gen,
                language,
                layout,
            });
        }

        let key = (page_id, effective_width, reader_mode, image_layout_gen);
        if self.search_cache_key != Some(key) {
            if let Some(ref query) = self.search_query {
                if let Some(ref cached) = self.cached_layout {
                    self.search_matches = find_matches(&cached.layout, query);
                    self.search_match_index = if self.search_matches.is_empty() {
                        None
                    } else {
                        Some(
                            self.search_match_index
                                .map_or(0, |i| i.min(self.search_matches.len() - 1)),
                        )
                    };
                }
            } else {
                self.search_matches.clear();
                self.search_match_index = None;
            }
            self.search_cache_key = Some(key);
        }

        self.cached_layout.as_ref().map(|c| &c.layout)
    }
}

pub struct App {
    static_engine: Arc<dyn Engine>,
    js_engine: Arc<dyn Engine>,
    tx: mpsc::Sender<LoadResult>,
    rx: mpsc::Receiver<LoadResult>,
    next_request_id: u64,
    next_tab_id: u64,
    default_js_mode: bool,
    language: Language,
    settings: Settings,
    settings_path: Option<PathBuf>,
    settings_corrupted: Option<SettingsError>,
    cli_overrides: CliOverrides,
    term_env: TermEnv,

    tabs: Vec<Tab>,
    active_tab: usize,
    bookmarks_path: Option<PathBuf>,
    bookmarks_cache: Vec<Bookmark>,
    history_path: Option<PathBuf>,
    history_entries: Vec<HistoryRecord>,
    history_corrupted: Option<StorageError>,

    http_client: Option<Arc<HttpClient>>,
    download_dir: Option<PathBuf>,
    download_tx: mpsc::Sender<DownloadEvent>,
    download_rx: mpsc::Receiver<DownloadEvent>,
    next_download_id: u64,
    active_download: Option<ActiveDownload>,
    pending_confirm: Option<ConfirmAction>,
    image_manager: ImageManager,
    image_layout_gen: u64,
    needs_graphics_clear: bool,

    pub mode: Mode,
    pub address_input: String,
    pub address_cursor: usize,
    pub address_suggestions: Vec<AddressSuggestion>,
    pub suggestion_index: Option<usize>,
    pub search_input: String,
    pub search_cursor: usize,
    pub field_edit: Option<FieldEdit>,
    pub viewport_height: usize,
    pub link_number_buf: String,
    pub status_message: String,
    pub should_quit: bool,
    pub mouse_capture: bool,
    pub hit_map: UiHitMap,
    pending_play: Option<PendingPlay>,
    startup_warning: Option<String>,
}

impl App {
    #[cfg(test)]
    pub fn new(engine: Arc<dyn Engine>) -> Self {
        Self::with_engines(Arc::clone(&engine), engine, false, None)
    }

    pub fn with_engines(
        static_engine: Arc<dyn Engine>,
        js_engine: Arc<dyn Engine>,
        js_mode: bool,
        bookmarks_path: Option<PathBuf>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let (download_tx, download_rx) = mpsc::channel();
        let bookmarks_cache = bookmarks_path
            .as_deref()
            .and_then(|p| storage::load_bookmarks(p).ok())
            .unwrap_or_default();
        Self {
            static_engine,
            js_engine,
            tx,
            rx,
            next_request_id: 0,
            next_tab_id: 2,
            default_js_mode: js_mode,
            language: Language::En,
            settings: Settings::default(),
            settings_path: None,
            settings_corrupted: None,
            cli_overrides: CliOverrides::default(),
            term_env: TermEnv {
                term: None,
                term_program: None,
                colorterm: None,
                kitty_window_id: false,
                ssh: false,
                display: false,
                wayland: false,
            },
            tabs: vec![Tab::new(1, js_mode)],
            active_tab: 0,
            bookmarks_path,
            bookmarks_cache,
            history_path: None,
            history_entries: Vec::new(),
            history_corrupted: None,
            http_client: None,
            download_dir: None,
            download_tx,
            download_rx,
            next_download_id: 0,
            active_download: None,
            pending_confirm: None,
            image_manager: ImageManager::new(None, false, None),
            image_layout_gen: 0,
            needs_graphics_clear: false,
            mode: Mode::Normal,
            address_input: String::new(),
            address_cursor: 0,
            address_suggestions: Vec::new(),
            suggestion_index: None,
            search_input: String::new(),
            search_cursor: 0,
            field_edit: None,
            viewport_height: 1,
            link_number_buf: String::new(),
            status_message: i18n::strings(Language::En).status_ready.to_string(),
            should_quit: false,
            mouse_capture: true,
            hit_map: UiHitMap::default(),
            pending_play: None,
            startup_warning: None,
        }
    }

    pub fn language(&self) -> Language {
        self.language
    }

    pub fn set_language(&mut self, lang: Language) {
        self.language = lang;
        self.settings.language = lang;
        for tab in &mut self.tabs {
            tab.invalidate_layout();
        }
        self.refresh_internal_pages_for_language();
    }

    pub fn configure_settings(
        &mut self,
        settings: Settings,
        path: Option<PathBuf>,
        corrupted: Option<SettingsError>,
        cli_overrides: CliOverrides,
        term_env: TermEnv,
    ) {
        self.language = settings.language;
        self.mouse_capture = settings.mouse_capture;
        self.default_js_mode = cli_overrides.js_mode || settings.default_js_mode;
        self.settings = settings;
        self.settings_path = path;
        self.cli_overrides = cli_overrides;
        self.term_env = term_env;
        if self.startup_warning.is_none() {
            self.status_message = i18n::strings(self.language).status_ready.to_string();
        }
        if let Some(err) = corrupted {
            let t = i18n::strings(self.language);
            let msg = format!("{}: {}", t.err_settings_prefix, err.localized(self.language));
            self.settings_corrupted = Some(err);
            self.set_startup_warning(msg);
        } else {
            self.settings_corrupted = None;
        }
    }

    pub fn effective_video_mode(&self) -> VideoMode {
        media::detect_mode(
            self.cli_overrides.video_mode.or(self.settings.video_mode),
            &self.term_env,
        )
    }

    #[cfg(test)]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    fn refresh_internal_pages_for_language(&mut self) {
        let lang = self.language;
        let bookmarks_cache = self.bookmarks_cache.clone();
        let history_entries = self.history_entries.clone();
        let settings_page = self.build_settings_page();
        for tab in &mut self.tabs {
            let url = tab.current_page().map(|p| p.url.as_str().to_owned());
            let new_page = match url.as_deref() {
                Some(HELP_PAGE_URL) => Some(build_help_page(lang)),
                Some(BOOKMARKS_PAGE_URL) => Some(storage::build_bookmarks_page(&bookmarks_cache, lang)),
                Some(HISTORY_PAGE_URL) => Some(storage::build_history_page(&history_entries, lang)),
                Some(SETTINGS_PAGE_URL) => Some(settings_page.clone()),
                _ => None,
            };
            if let Some(page) = new_page {
                let prev_selected = tab.selected_target;
                tab.replace_current_page_preserving_scroll(page);
                tab.selected_target = prev_selected;
            }
        }
    }

    pub fn set_history_path(&mut self, path: Option<PathBuf>) {
        self.history_path = path.clone();
        self.history_entries.clear();
        self.history_corrupted = None;
        if let Some(ref p) = path {
            match storage::load_history(p) {
                Ok(entries) => self.history_entries = entries,
                Err(err) => {
                    let t = i18n::strings(self.language);
                    let msg = format!("{}: {}", t.err_history_prefix, err.localized(self.language));
                    self.history_corrupted = Some(err);
                    self.set_startup_warning(msg);
                }
            }
        }
    }

    pub fn set_downloader(&mut self, client: Arc<HttpClient>, download_dir: Option<PathBuf>) {
        self.image_manager.set_client(Arc::clone(&client));
        self.http_client = Some(client);
        self.download_dir = download_dir;
    }

    pub fn set_image_picker(&mut self, picker: Option<Picker>, disabled_by_flag: bool) {
        self.image_manager =
            ImageManager::new(picker, disabled_by_flag, self.http_client.clone());
        self.image_layout_gen = self.image_layout_gen.wrapping_add(1);
    }

    pub fn images_supported(&self) -> bool {
        self.image_manager.is_supported()
    }

    pub fn images_enabled(&self) -> bool {
        self.image_manager.is_enabled()
    }

    pub fn images_is_kitty(&self) -> bool {
        self.image_manager.is_kitty()
    }

    pub fn images_is_tmux(&self) -> bool {
        self.image_manager.is_tmux()
    }

    pub fn toggle_images(&mut self) {
        let t = i18n::strings(self.language);
        match self.image_manager.toggle() {
            Ok(true) => {
                self.image_layout_gen = self.image_layout_gen.wrapping_add(1);
                self.status_message = t.status_images_on.to_string();
            }
            Ok(false) => {
                self.image_layout_gen = self.image_layout_gen.wrapping_add(1);
                self.needs_graphics_clear = true;
                self.status_message = t.status_images_off.to_string();
            }
            Err(ImageToggleError::DisabledByFlag) => {
                self.status_message = t.status_images_disabled_by_flag.to_string();
            }
            Err(ImageToggleError::NotSupported) => {
                self.status_message = t.status_images_unsupported.to_string();
            }
        }
    }

    pub fn invalidate_image_transmissions(&mut self) {
        self.image_manager.invalidate_transmissions();
        self.image_layout_gen = self.image_layout_gen.wrapping_add(1);
    }

    pub fn take_needs_graphics_clear(&mut self) -> bool {
        std::mem::take(&mut self.needs_graphics_clear)
    }

    pub fn request_visible_images(
        &mut self,
        scroll: usize,
        viewport_height: usize,
        max_cols: u16,
    ) {
        if !self.image_manager.is_enabled() || max_cols == 0 {
            return;
        }
        let min_line = scroll.saturating_sub(VIEWPORT_MARGIN_LINES);
        let max_line = scroll
            .saturating_add(viewport_height)
            .saturating_add(VIEWPORT_MARGIN_LINES);

        let urls: Vec<Url> = self
            .tab()
            .cached_layout
            .as_ref()
            .map(|c| {
                c.layout
                    .images
                    .iter()
                    .filter(|img| {
                        img.start_line.saturating_add(img.rows as usize) >= min_line
                            && img.start_line <= max_line
                    })
                    .map(|img| img.url.clone())
                    .collect()
            })
            .unwrap_or_default();

        if !urls.is_empty() {
            self.image_manager.request_images(&urls, max_cols);
        }
    }

    pub fn image_protocol_for(&mut self, url: &Url, max_cols: u16) -> Option<&SlicedProtocol> {
        self.image_manager.protocol_for(url, max_cols)
    }

    pub fn set_cookie_warning(&mut self, msg: String) {
        self.set_startup_warning(msg);
    }

    fn set_startup_warning(&mut self, msg: String) {
        self.status_message = msg.clone();
        match &mut self.startup_warning {
            Some(existing) => {
                existing.push_str(" | ");
                existing.push_str(&msg);
                self.status_message = existing.clone();
            }
            None => {
                self.startup_warning = Some(msg);
            }
        }
    }

    pub fn active_download_info(&self) -> Option<(&str, u64, Option<u64>)> {
        self.active_download
            .as_ref()
            .map(|dl| (dl.filename.as_str(), dl.downloaded, dl.total))
    }

    pub fn cancel_active_download_for_exit(&mut self) {
        if let Some(ref dl) = self.active_download {
            dl.cancel.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub fn with_bookmarks_path(mut self, path: PathBuf) -> Self {
        self.bookmarks_cache = storage::load_bookmarks(&path).unwrap_or_default();
        self.bookmarks_path = Some(path);
        self
    }

    #[cfg(test)]
    pub fn with_history_path(mut self, path: PathBuf) -> Self {
        self.set_history_path(Some(path));
        self
    }

    fn tab(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active_tab]
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn tab_summaries(&self) -> Vec<TabSummary> {
        let fallback = i18n::strings(self.language).new_tab_title;
        self.tabs
            .iter()
            .enumerate()
            .map(|(idx, tab)| {
                let title = tab
                    .current_page()
                    .map(|p| sanitize_inline(&p.title))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| fallback.to_owned());
                TabSummary {
                    title,
                    active: idx == self.active_tab,
                    loading: tab.loading,
                    js_mode: tab.js_mode,
                }
            })
            .collect()
    }

    pub fn current_page(&self) -> Option<&Page> {
        self.tab().current_page()
    }

    pub fn js_mode(&self) -> bool {
        self.tab().js_mode
    }

    pub fn reader_mode(&self) -> bool {
        self.tab().reader_mode
    }

    pub fn search_matches(&self) -> &[SearchMatch] {
        &self.tab().search_matches
    }

    pub fn active_search_match(&self) -> Option<usize> {
        self.tab().search_match_index
    }

    pub fn current_layout(&self) -> Option<&PageLayout> {
        self.tab().cached_layout.as_ref().map(|c| &c.layout)
    }

    pub fn address_bar(&self) -> &str {
        &self.tab().address_bar
    }

    pub fn loading(&self) -> bool {
        self.tab().loading
    }

    pub fn scroll(&self) -> usize {
        self.tab().scroll
    }

    pub fn selected_target(&self) -> Option<usize> {
        self.tab().selected_target
    }

    pub fn set_layout_metrics(&mut self, total_lines: usize, scroll: usize) {
        let tab = self.tab_mut();
        tab.total_lines = total_lines;
        tab.scroll = scroll;
    }

    /// Computes or returns the cached layout for the active tab's `(page_id, width)` pair.
    pub fn ensure_layout(&mut self, width: usize) -> Option<&PageLayout> {
        let layout_gen = self.image_layout_gen;
        let lang = self.language;
        let idx = self.active_tab;
        self.tabs[idx].ensure_layout(width, layout_gen, lang, &self.image_manager)
    }

    pub fn open_url(&mut self, url: Url) {
        if youtube::is_youtube_video_url(&url) {
            self.request_play(url, MediaKind::Video);
        } else {
            self.start_load(url);
        }
    }

    pub fn start_load(&mut self, url: Url) {
        self.start_load_inner(url, false);
    }

    fn start_load_inner(&mut self, url: Url, replace_current: bool) {
        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let display_url = sanitize_inline(url.as_str());

        let (tab_id, use_js) = {
            let tab = self.tab_mut();
            tab.active_request_id = Some(request_id);
            tab.loading = true;
            tab.address_bar = display_url.clone();
            (tab.id, tab.js_mode)
        };

        self.link_number_buf.clear();
        self.status_message = i18n::fmt_loading(self.language, &display_url);

        let engine = if use_js {
            Arc::clone(&self.js_engine)
        } else {
            Arc::clone(&self.static_engine)
        };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let outcome = match engine.load_in_tab(tab_id, &url) {
                Ok(page) => LoadOutcome::Page(page),
                Err(EngineError::Net(NetError::DownloadRequired(offer))) => {
                    LoadOutcome::Download(*offer)
                }
                Err(err) => LoadOutcome::EngineError(err),
            };
            let _ = tx.send(LoadResult {
                tab_id,
                request_id,
                replace_current,
                from_post: false,
                outcome,
            });
        });
    }

    pub fn toggle_js_mode(&mut self) {
        let (reload_url, was_post) = {
            let tab = self.tab_mut();
            tab.js_mode = !tab.js_mode;
            let from_post = tab.current_is_from_post();
            let url = if from_post {
                None
            } else {
                tab.current_page()
                    .filter(|p| matches!(p.url.scheme(), "http" | "https"))
                    .map(|p| p.url.clone())
            };
            (url, from_post)
        };

        if let Some(url) = reload_url {
            self.start_load_inner(url, true);
        } else if was_post {
            let t = i18n::strings(self.language);
            self.status_message = if self.js_mode() {
                t.status_js_on_post.to_string()
            } else {
                t.status_js_off_post.to_string()
            };
        } else {
            let t = i18n::strings(self.language);
            self.status_message = if self.js_mode() {
                t.status_js_on.to_string()
            } else {
                t.status_js_off.to_string()
            };
        }
    }

    pub fn start_youtube_search(&mut self, query: String) {
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            self.status_message = i18n::strings(self.language).status_yt_empty.to_string();
            return;
        }

        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let clean_query = sanitize_inline(&trimmed);

        let tab_id = {
            let tab = self.tab_mut();
            tab.active_request_id = Some(request_id);
            tab.loading = true;
            tab.address_bar = format!(":yt {clean_query}");
            tab.id
        };

        self.link_number_buf.clear();
        self.status_message = i18n::fmt_yt_searching(self.language, &clean_query);

        let tx = self.tx.clone();
        thread::spawn(move || {
            let outcome = match youtube::search(&trimmed) {
                Ok(videos) => LoadOutcome::YoutubeResults {
                    query: trimmed,
                    videos,
                },
                Err(err) => LoadOutcome::YoutubeError(err),
            };
            let _ = tx.send(LoadResult {
                tab_id,
                request_id,
                replace_current: false,
                from_post: false,
                outcome,
            });
        });
    }

    pub fn new_tab(&mut self) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(Tab::new(id, self.default_js_mode));
        self.active_tab = self.tabs.len() - 1;
        self.link_number_buf.clear();
        if self.images_enabled() && !self.images_is_kitty() {
            self.needs_graphics_clear = true;
        }
        self.status_message = i18n::fmt_new_tab(self.language, self.active_tab + 1, self.tabs.len());
    }

    pub fn close_tab(&mut self) {
        if self.tabs.len() <= 1 {
            self.status_message = i18n::strings(self.language)
                .status_cannot_close_last_tab
                .to_string();
            return;
        }
        let closed = self.tabs.remove(self.active_tab);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        let js_engine = Arc::clone(&self.js_engine);
        let closed_id = closed.id;
        thread::spawn(move || {
            js_engine.close_tab(closed_id);
        });
        self.link_number_buf.clear();
        if self.images_enabled() && !self.images_is_kitty() {
            self.needs_graphics_clear = true;
        }
        self.status_message =
            i18n::fmt_closed_tab(self.language, self.active_tab + 1, self.tabs.len());
    }

    pub fn prev_tab(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.active_tab = if self.active_tab == 0 {
            self.tabs.len() - 1
        } else {
            self.active_tab - 1
        };
        self.link_number_buf.clear();
        if self.images_enabled() && !self.images_is_kitty() {
            self.needs_graphics_clear = true;
        }
        self.status_message =
            i18n::fmt_switched_tab(self.language, self.active_tab + 1, self.tabs.len());
    }

    pub fn next_tab(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.active_tab = (self.active_tab + 1) % self.tabs.len();
        self.link_number_buf.clear();
        if self.images_enabled() && !self.images_is_kitty() {
            self.needs_graphics_clear = true;
        }
        self.status_message =
            i18n::fmt_switched_tab(self.language, self.active_tab + 1, self.tabs.len());
    }

    pub fn add_bookmark(&mut self) {
        let lang = self.language;
        let t = i18n::strings(lang);
        let Some(page) = self.current_page().cloned() else {
            self.status_message = t.status_no_page_to_bookmark.to_string();
            return;
        };
        if !matches!(page.url.scheme(), "http" | "https") {
            self.status_message = t.status_cannot_bookmark_page.to_string();
            return;
        }
        let Some(path) = self.bookmarks_path.clone() else {
            self.status_message = format!(
                "{}: {}",
                t.err_bookmarks_prefix,
                StorageError::NoDataDir.localized(lang)
            );
            return;
        };

        let mut bookmarks = match storage::load_bookmarks(&path) {
            Ok(list) => list,
            Err(err) => {
                self.status_message =
                    format!("{}: {}", t.err_bookmarks_prefix, err.localized(lang));
                return;
            }
        };

        if bookmarks.iter().any(|b| b.url == page.url) {
            self.status_message = t.status_already_bookmarked.to_string();
            return;
        }

        let title = sanitize_inline(&page.title).trim().to_owned();
        let clean_title = if title.is_empty() {
            sanitize_inline(page.url.as_str())
        } else {
            title
        };
        bookmarks.push(Bookmark {
            title: clean_title.clone(),
            url: page.url,
        });

        match storage::save_bookmarks(&path, &bookmarks) {
            Ok(()) => {
                self.bookmarks_cache = bookmarks;
                self.status_message = i18n::fmt_bookmark_added(lang, &clean_title);
            }
            Err(err) => {
                self.status_message =
                    format!("{}: {}", t.err_bookmarks_prefix, err.localized(lang));
            }
        }
    }

    pub fn open_bookmarks(&mut self) {
        let lang = self.language;
        let t = i18n::strings(lang);
        let Some(path) = self.bookmarks_path.clone() else {
            self.status_message = format!(
                "{}: {}",
                t.err_bookmarks_prefix,
                StorageError::NoDataDir.localized(lang)
            );
            return;
        };

        let bookmarks = match storage::load_bookmarks(&path) {
            Ok(list) => list,
            Err(err) => {
                self.status_message =
                    format!("{}: {}", t.err_bookmarks_prefix, err.localized(lang));
                return;
            }
        };
        self.bookmarks_cache = bookmarks.clone();

        let page = storage::build_bookmarks_page(&bookmarks, lang);
        let already_on_bookmarks = self
            .current_page()
            .is_some_and(|p| p.url.as_str() == BOOKMARKS_PAGE_URL);

        {
            let tab = self.tab_mut();
            tab.active_request_id = None;
            tab.loading = false;
            if already_on_bookmarks {
                tab.replace_current_page(page);
            } else {
                tab.push_history_page(page);
            }
        }
        self.link_number_buf.clear();
        self.status_message = i18n::fmt_bookmarks_count(lang, bookmarks.len());
    }

    fn delete_selected_bookmark(&mut self) {
        let is_bookmarks_page = self
            .current_page()
            .is_some_and(|p| p.url.as_str() == BOOKMARKS_PAGE_URL);
        if !is_bookmarks_page {
            return;
        }
        let lang = self.language;
        let t = i18n::strings(lang);

        let target = if !self.link_number_buf.is_empty() {
            let raw = std::mem::take(&mut self.link_number_buf);
            let Ok(number) = raw.parse::<usize>() else {
                self.status_message = i18n::fmt_invalid_bookmark_num(lang, &raw);
                return;
            };
            self.tab()
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.iter().find(|t| t.number == number))
                .cloned()
        } else if let Some(idx) = self.tab().selected_target {
            self.tab()
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.get(idx))
                .cloned()
        } else {
            None
        };

        let Some(target) = target else {
            self.status_message = t.status_select_bookmark_to_delete.to_string();
            return;
        };

        let Some(path) = self.bookmarks_path.clone() else {
            self.status_message = format!(
                "{}: {}",
                t.err_bookmarks_prefix,
                StorageError::NoDataDir.localized(lang)
            );
            return;
        };

        let mut bookmarks = match storage::load_bookmarks(&path) {
            Ok(list) => list,
            Err(err) => {
                self.status_message =
                    format!("{}: {}", t.err_bookmarks_prefix, err.localized(lang));
                return;
            }
        };

        let Some(pos) = bookmarks.iter().position(|b| b.url == target.url) else {
            self.status_message = t.status_bookmark_not_found.to_string();
            return;
        };
        let removed = bookmarks.remove(pos);

        if let Err(err) = storage::save_bookmarks(&path, &bookmarks) {
            self.status_message = format!("{}: {}", t.err_bookmarks_prefix, err.localized(lang));
            return;
        }
        self.bookmarks_cache = bookmarks.clone();

        let refreshed = storage::build_bookmarks_page(&bookmarks, lang);
        self.tab_mut().replace_current_page(refreshed);
        self.link_number_buf.clear();
        self.status_message = i18n::fmt_bookmark_deleted(lang, &sanitize_inline(&removed.title));
    }

    pub fn open_history(&mut self) {
        let lang = self.language;
        let t = i18n::strings(lang);
        if let Some(ref err) = self.history_corrupted {
            self.status_message = format!("{}: {}", t.err_history_prefix, err.localized(lang));
            return;
        }
        if self.history_path.is_none() {
            self.status_message = format!(
                "{}: {}",
                t.err_history_prefix,
                StorageError::NoDataDir.localized(lang)
            );
            return;
        }

        let page = storage::build_history_page(&self.history_entries, lang);
        let already_on_history = self
            .current_page()
            .is_some_and(|p| p.url.as_str() == HISTORY_PAGE_URL);

        {
            let tab = self.tab_mut();
            tab.active_request_id = None;
            tab.loading = false;
            if already_on_history {
                tab.replace_current_page(page);
            } else {
                tab.push_history_page(page);
            }
        }
        self.link_number_buf.clear();
        self.status_message = i18n::fmt_history_count(lang, self.history_entries.len());
    }

    fn request_clear_history(&mut self) {
        let is_history_page = self
            .current_page()
            .is_some_and(|p| p.url.as_str() == HISTORY_PAGE_URL);
        if !is_history_page {
            return;
        }
        let lang = self.language;
        let t = i18n::strings(lang);
        if let Some(ref err) = self.history_corrupted {
            self.status_message = format!("{}: {}", t.err_history_prefix, err.localized(lang));
            return;
        }
        if self.history_entries.is_empty() {
            self.status_message = t.status_history_already_empty.to_string();
            return;
        }

        self.pending_confirm = Some(ConfirmAction::ClearHistory);
        self.mode = Mode::Confirming;
        self.link_number_buf.clear();
        self.status_message = t.status_confirm_clear_history.to_string();
    }

    fn clear_history_confirmed(&mut self) {
        let lang = self.language;
        let t = i18n::strings(lang);
        if let Some(ref err) = self.history_corrupted {
            self.status_message = format!("{}: {}", t.err_history_prefix, err.localized(lang));
            return;
        }
        let Some(ref path) = self.history_path else {
            self.status_message = format!(
                "{}: {}",
                t.err_history_prefix,
                StorageError::NoDataDir.localized(lang)
            );
            return;
        };

        if let Err(err) = storage::save_history(path, &[]) {
            self.status_message = format!("{}: {}", t.err_history_prefix, err.localized(lang));
            return;
        }

        self.history_entries.clear();
        if self
            .current_page()
            .is_some_and(|p| p.url.as_str() == HISTORY_PAGE_URL)
        {
            let refreshed = storage::build_history_page(&self.history_entries, lang);
            self.tab_mut().replace_current_page(refreshed);
        }
        self.status_message = t.status_history_cleared.to_string();
    }

    fn record_persistent_history(&mut self, url: &Url, title: &str) -> Option<String> {
        if self.history_corrupted.is_some() {
            return None;
        }
        if !storage::record_history_visit(&mut self.history_entries, url, title) {
            return None;
        }
        if let Some(ref path) = self.history_path
            && let Err(err) = storage::save_history(path, &self.history_entries)
        {
            let lang = self.language;
            let t = i18n::strings(lang);
            return Some(format!(
                "{}: {}",
                t.err_history_save_prefix,
                err.localized(lang)
            ));
        }
        None
    }

    fn prompt_download(&mut self, offer: DownloadOffer) {
        let lang = self.language;
        let t = i18n::strings(lang);
        if !matches!(offer.url.scheme(), "http" | "https") {
            self.status_message = format!(
                "{}: {}",
                t.err_download_prefix,
                NetError::UnsupportedScheme(offer.url.scheme().to_string()).localized(lang)
            );
            return;
        }
        if self.active_download.is_some() {
            self.status_message = t.status_download_already_active.to_string();
            return;
        }
        let size_str = offer
            .content_length
            .map(net::format_byte_size)
            .unwrap_or_else(|| t.status_unknown_size.to_string());
        let name = sanitize_inline(&offer.filename);
        self.status_message = i18n::fmt_confirm_download(lang, &name, &size_str);
        self.pending_confirm = Some(ConfirmAction::Download(offer));
        self.mode = Mode::Confirming;
        self.link_number_buf.clear();
    }

    fn download_selected_target(&mut self) {
        let lang = self.language;
        let t = i18n::strings(lang);
        let target = if !self.link_number_buf.is_empty() {
            let raw = std::mem::take(&mut self.link_number_buf);
            let Ok(number) = raw.parse::<usize>() else {
                self.status_message = i18n::fmt_invalid_link_num(lang, &raw);
                return;
            };
            self.tab()
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.iter().find(|t| t.number == number))
                .cloned()
        } else if let Some(idx) = self.tab().selected_target {
            self.tab()
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.get(idx))
                .cloned()
        } else {
            None
        };

        let Some(target) = target else {
            self.status_message = t.status_select_link_to_download.to_string();
            return;
        };

        if matches!(target.kind, TargetKind::Field { .. } | TargetKind::Clickable) {
            self.status_message = t.status_cannot_download_element.to_string();
            return;
        }

        if !matches!(target.url.scheme(), "http" | "https") {
            self.status_message = format!(
                "{}: {}",
                t.err_download_prefix,
                NetError::UnsupportedScheme(target.url.scheme().to_string()).localized(lang)
            );
            return;
        }

        if self.active_download.is_some() {
            self.status_message = t.status_download_already_active.to_string();
            return;
        }

        let Some(client) = self.http_client.as_ref().map(Arc::clone) else {
            self.status_message = t.status_no_http_client.to_string();
            return;
        };

        let url = target.url;
        self.status_message = i18n::fmt_probing_download(lang, &sanitize_inline(url.as_str()));

        let tx = self.download_tx.clone();
        thread::spawn(move || {
            let res = client.probe_download(&url);
            let _ = tx.send(DownloadEvent::ProbeReady(res));
        });
    }

    fn start_download(&mut self, offer: DownloadOffer) {
        let lang = self.language;
        let t = i18n::strings(lang);
        if !matches!(offer.url.scheme(), "http" | "https") {
            self.status_message = format!(
                "{}: {}",
                t.err_download_prefix,
                NetError::UnsupportedScheme(offer.url.scheme().to_string()).localized(lang)
            );
            return;
        }
        let Some(client) = self.http_client.as_ref().map(Arc::clone) else {
            self.status_message = t.status_no_http_client.to_string();
            return;
        };
        let dir = match self.download_dir.clone() {
            Some(d) => d,
            None => match net::default_download_dir() {
                Ok(d) => d,
                Err(err) => {
                    self.status_message =
                        format!("{}: {}", t.err_download_prefix, err.localized(lang));
                    return;
                }
            },
        };

        self.next_download_id += 1;
        let id = self.next_download_id;
        let cancel = Arc::new(AtomicBool::new(false));
        let clean_name = sanitize_inline(&offer.filename);

        self.active_download = Some(ActiveDownload {
            id,
            filename: clean_name.clone(),
            downloaded: 0,
            total: offer.content_length,
            cancel: Arc::clone(&cancel),
        });
        self.status_message = i18n::fmt_downloading(lang, &clean_name);

        let tx = self.download_tx.clone();
        thread::spawn(move || {
            let progress_tx = tx.clone();
            let res = client.download_to_dir(
                &offer.url,
                &offer.filename,
                &dir,
                MAX_DOWNLOAD_BYTES,
                &cancel,
                |downloaded, total| {
                    let _ = progress_tx.send(DownloadEvent::Progress {
                        id,
                        downloaded,
                        total,
                    });
                },
            );
            let ev = match res {
                Ok((path, bytes)) => DownloadEvent::Finished { id, path, bytes },
                Err(NetError::DownloadCancelled) => DownloadEvent::Cancelled {
                    id,
                    filename: offer.filename,
                },
                Err(err) => DownloadEvent::Failed { id, error: err },
            };
            let _ = tx.send(ev);
        });
    }

    fn cancel_active_download(&mut self) {
        if let Some(ref dl) = self.active_download {
            dl.cancel.store(true, Ordering::Relaxed);
            self.status_message =
                i18n::fmt_cancelling_download(self.language, &sanitize_inline(&dl.filename));
        } else {
            self.status_message = i18n::strings(self.language)
                .status_no_active_download
                .to_string();
        }
    }

    fn update_address_suggestions(&mut self) {
        let query = self.address_input.trim().to_lowercase();
        let mut ranked: Vec<(u8, usize, AddressSuggestion)> = Vec::new();
        let mut seen_urls = std::collections::HashSet::new();

        // Bookmarks first for deduplication so a URL in both gets marked as bookmark.
        for (idx, bm) in self.bookmarks_cache.iter().enumerate() {
            let url_str = sanitize_inline(bm.url.as_str());
            if let Some(rank) = match_suggestion_rank(&query, &url_str, &bm.title)
                && seen_urls.insert(url_str.clone())
            {
                ranked.push((
                    rank,
                    idx,
                    AddressSuggestion {
                        is_bookmark: true,
                        title: sanitize_inline(&bm.title),
                        url: url_str,
                    },
                ));
            }
        }

        let offset = self.bookmarks_cache.len();
        for (idx, rec) in self.history_entries.iter().enumerate() {
            let url_str = sanitize_inline(rec.url.as_str());
            if let Some(rank) = match_suggestion_rank(&query, &url_str, &rec.title)
                && seen_urls.insert(url_str.clone())
            {
                ranked.push((
                    rank,
                    offset + idx,
                    AddressSuggestion {
                        is_bookmark: false,
                        title: sanitize_inline(&rec.title),
                        url: url_str,
                    },
                ));
            }
        }

        ranked.sort_by_key(|(rank, order, _)| (*rank, *order));
        self.address_suggestions = ranked
            .into_iter()
            .take(MAX_ADDRESS_SUGGESTIONS)
            .map(|(_, _, item)| item)
            .collect();
        self.suggestion_index = None;
    }

    fn cycle_address_suggestion(&mut self, forward: bool) {
        let count = self.address_suggestions.len();
        if count == 0 {
            return;
        }
        let next = match (self.suggestion_index, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(i), true) => (i + 1) % count,
            (Some(0), false) => count - 1,
            (Some(i), false) => i - 1,
        };
        self.suggestion_index = Some(next);
        self.address_input = self.address_suggestions[next].url.clone();
        self.address_cursor = self.address_input.chars().count();
    }

    fn request_play(&mut self, url: Url, kind: MediaKind) {
        self.link_number_buf.clear();
        self.status_message = i18n::fmt_playing(self.language, &sanitize_inline(url.as_str()));
        self.pending_play = Some(PendingPlay { url, kind });
    }

    pub fn take_pending_play(&mut self) -> Option<PendingPlay> {
        self.pending_play.take()
    }

    pub fn finish_play(&mut self, url: &Url, result: Result<(), MediaError>) {
        let lang = self.language;
        let t = i18n::strings(lang);
        match result {
            Ok(()) => {
                self.status_message =
                    i18n::fmt_play_finished(lang, &sanitize_inline(url.as_str()));
            }
            Err(err) => {
                self.status_message = format!("{}: {}", t.err_play_prefix, err.localized(lang));
            }
        }
    }

    /// Single entry point for opening any selectable target (link, image, clickable, or form field).
    pub fn open_target(&mut self, target: &Target) {
        match target.kind {
            TargetKind::Image => self.request_play(target.url.clone(), MediaKind::Image),
            TargetKind::Link => self.open_url(target.url.clone()),
            TargetKind::Field { form, field } => self.activate_field(form, field),
            TargetKind::Clickable => {
                if let Some(dom_id) = target.dom_id.clone() {
                    let status = i18n::strings(self.language)
                        .status_clicking_element
                        .to_string();
                    self.start_js_interaction(JsAction::Click { dom_id }, status, false, false);
                }
            }
        }
    }

    fn start_js_interaction(
        &mut self,
        action: JsAction,
        status: String,
        was_submit: bool,
        had_password: bool,
    ) {
        let Some(snapshot_id) = self.tab().current_page().and_then(|p| p.snapshot_id) else {
            self.status_message = i18n::strings(self.language)
                .status_no_active_js_page
                .to_string();
            return;
        };

        self.next_request_id += 1;
        let request_id = self.next_request_id;
        let tab_id = {
            let tab = self.tab_mut();
            tab.active_request_id = Some(request_id);
            tab.loading = true;
            tab.id
        };

        self.link_number_buf.clear();
        self.status_message = status;

        let engine = Arc::clone(&self.js_engine);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let outcome = match engine.interact(tab_id, snapshot_id, &action) {
                Ok(JsInteractionOutcome::Updated(page)) => LoadOutcome::JsUpdated {
                    page,
                    was_submit,
                    had_password,
                },
                Ok(JsInteractionOutcome::Stale { page, reason }) => {
                    LoadOutcome::JsStale { page, reason }
                }
                Err(err) => LoadOutcome::EngineError(err),
            };
            let _ = tx.send(LoadResult {
                tab_id,
                request_id,
                replace_current: false,
                from_post: was_submit,
                outcome,
            });
        });
    }

    fn is_on_settings_page(&self) -> bool {
        self.current_page()
            .is_some_and(|p| p.url.as_str() == SETTINGS_PAGE_URL)
    }

    pub fn open_settings(&mut self) {
        let page = self.build_settings_page();
        let already_on_settings = self.is_on_settings_page();
        {
            let tab = self.tab_mut();
            tab.active_request_id = None;
            tab.loading = false;
            if already_on_settings {
                tab.replace_current_page(page);
            } else {
                tab.push_history_page(page);
            }
        }
        self.link_number_buf.clear();
        self.status_message = i18n::strings(self.language).status_settings_hint.to_string();
    }

    fn build_settings_page(&self) -> Page {
        let lang = self.language;
        let t = i18n::strings(lang);
        let url = Url::parse(SETTINGS_PAGE_URL).expect("valid static settings URL");

        let mut blocks = Vec::new();
        blocks.push(Block::Heading {
            level: 1,
            spans: vec![Span::Text(t.settings_heading.to_owned())],
        });
        blocks.push(Block::Paragraph(vec![Span::Text(
            t.settings_hint.to_owned(),
        )]));

        if let Some(ref err) = self.settings_corrupted {
            blocks.push(Block::Paragraph(vec![Span::Text(format!(
                "{} ({})",
                t.settings_corrupted_note,
                err.localized(lang)
            ))]));
        }

        if std::env::var_os(net::SEARCH_ENV_VAR).is_some() {
            blocks.push(Block::Paragraph(vec![Span::Text(
                t.settings_search_env_note.to_owned(),
            )]));
        }

        if self.cli_overrides.video_mode.is_some()
            || self.cli_overrides.image_mode.is_some()
            || self.cli_overrides.js_mode
        {
            blocks.push(Block::Paragraph(vec![Span::Text(
                t.settings_cli_override_note.to_owned(),
            )]));
        }

        let lang_options: Vec<SelectOption> = Language::all()
            .iter()
            .map(|l| SelectOption {
                value: l.code().to_owned(),
                label: l.display_name().to_owned(),
            })
            .collect();

        let image_options: Vec<SelectOption> = ImageMode::all()
            .iter()
            .map(|m| SelectOption {
                value: m.as_str().to_owned(),
                label: m.as_str().to_owned(),
            })
            .collect();

        let mut video_options = vec![SelectOption {
            value: "auto".to_owned(),
            label: t.settings_auto.to_owned(),
        }];
        for mode in VideoMode::all() {
            video_options.push(SelectOption {
                value: mode.as_str().to_owned(),
                label: mode.as_str().to_owned(),
            });
        }

        let fields = vec![
            Field {
                name: "language".to_owned(),
                label: t.settings_label_language.to_owned(),
                value: self.settings.language.code().to_owned(),
                kind: FieldKind::Select {
                    options: lang_options,
                },
                disabled: false,
                dom_id: None,
                password_len: None,
            },
            Field {
                name: "search_template".to_owned(),
                label: t.settings_label_search.to_owned(),
                value: self.settings.search_template.clone(),
                kind: FieldKind::Text,
                disabled: false,
                dom_id: None,
                password_len: None,
            },
            Field {
                name: "image_mode".to_owned(),
                label: t.settings_label_images.to_owned(),
                value: self.settings.image_mode.as_str().to_owned(),
                kind: FieldKind::Select {
                    options: image_options,
                },
                disabled: false,
                dom_id: None,
                password_len: None,
            },
            Field {
                name: "mouse_capture".to_owned(),
                label: t.settings_label_mouse.to_owned(),
                value: "on".to_owned(),
                kind: FieldKind::Checkbox {
                    checked: self.settings.mouse_capture,
                },
                disabled: false,
                dom_id: None,
                password_len: None,
            },
            Field {
                name: "default_js_mode".to_owned(),
                label: t.settings_label_js.to_owned(),
                value: "on".to_owned(),
                kind: FieldKind::Checkbox {
                    checked: self.settings.default_js_mode,
                },
                disabled: false,
                dom_id: None,
                password_len: None,
            },
            Field {
                name: "video_mode".to_owned(),
                label: t.settings_label_video.to_owned(),
                value: self
                    .settings
                    .video_mode
                    .map_or("auto", VideoMode::as_str)
                    .to_owned(),
                kind: FieldKind::Select {
                    options: video_options,
                },
                disabled: false,
                dom_id: None,
                password_len: None,
            },
        ];

        for field_idx in 0..fields.len() {
            blocks.push(Block::Field {
                form: 0,
                field: field_idx,
            });
        }

        let form = Form {
            method: FormMethod::Get,
            action: url.clone(),
            enctype: FormEnctype::UrlEncoded,
            fields,
            is_implicit: true,
        };

        Page {
            url,
            title: t.settings_title.to_owned(),
            blocks,
            reader_blocks: None,
            forms: vec![form],
            snapshot_id: None,
        }
    }

    fn persist_settings_change(&mut self, next: Settings) -> Result<(), String> {
        let lang = next.language;
        let t = i18n::strings(self.language);
        if let Some(ref err) = self.settings_corrupted {
            return Err(format!(
                "{}: {}",
                t.err_settings_prefix,
                err.localized(self.language)
            ));
        }
        if let Some(ref path) = self.settings_path
            && let Err(err) = settings::save_settings(path, &next)
        {
            return Err(format!(
                "{}: {}",
                t.err_settings_prefix,
                err.localized(lang)
            ));
        }
        self.settings = next;
        Ok(())
    }

    fn refresh_settings_page_preserving_selection(&mut self) {
        if !self.is_on_settings_page() {
            return;
        }
        let prev_selected = self.tab().selected_target;
        let page = self.build_settings_page();
        self.tab_mut().replace_current_page_preserving_scroll(page);
        self.tab_mut().selected_target = prev_selected;
    }

    fn activate_settings_field(&mut self, field_idx: usize) {
        match field_idx {
            0 => {
                // Language: cycle immediately without restart.
                let all = Language::all();
                let cur = all
                    .iter()
                    .position(|&l| l == self.settings.language)
                    .unwrap_or(0);
                let next_lang = all[(cur + 1) % all.len()];
                let mut next = self.settings.clone();
                next.language = next_lang;
                match self.persist_settings_change(next) {
                    Ok(()) => {
                        self.set_language(next_lang);
                        self.status_message =
                            i18n::strings(next_lang).settings_saved.to_string();
                    }
                    Err(msg) => {
                        self.status_message = msg;
                    }
                }
            }
            1 => {
                // Search engine template: open text field editor.
                let t = i18n::strings(self.language);
                let current = self.settings.search_template.clone();
                let cursor = current.chars().count();
                self.field_edit = Some(FieldEdit {
                    form: 0,
                    field: 1,
                    label: t.settings_label_search.to_owned(),
                    value: current,
                    cursor,
                    is_password: false,
                });
                self.mode = Mode::EditingField;
                self.link_number_buf.clear();
                self.status_message = t.status_editing_field.to_string();
            }
            2 => {
                // Inline image mode.
                let all = ImageMode::all();
                let cur = all
                    .iter()
                    .position(|&m| m == self.settings.image_mode)
                    .unwrap_or(0);
                let next_mode = all[(cur + 1) % all.len()];
                let mut next = self.settings.clone();
                next.image_mode = next_mode;
                match self.persist_settings_change(next) {
                    Ok(()) => {
                        let t = i18n::strings(self.language);
                        if next_mode == ImageMode::Off {
                            if self.image_manager.is_enabled() {
                                self.needs_graphics_clear = true;
                            }
                            self.image_manager.disable();
                            self.image_layout_gen = self.image_layout_gen.wrapping_add(1);
                            self.status_message = t.settings_saved.to_string();
                        } else if !self.image_manager.is_supported() {
                            self.status_message = t.settings_images_restart_note.to_string();
                        } else {
                            self.status_message = t.settings_saved.to_string();
                        }
                        self.refresh_settings_page_preserving_selection();
                    }
                    Err(msg) => {
                        self.status_message = msg;
                    }
                }
            }
            3 => {
                // Mouse capture.
                let mut next = self.settings.clone();
                next.mouse_capture = !next.mouse_capture;
                let new_val = next.mouse_capture;
                match self.persist_settings_change(next) {
                    Ok(()) => {
                        self.mouse_capture = new_val;
                        self.refresh_settings_page_preserving_selection();
                        self.status_message =
                            i18n::strings(self.language).settings_saved.to_string();
                    }
                    Err(msg) => {
                        self.status_message = msg;
                    }
                }
            }
            4 => {
                // Default JS mode for new tabs.
                let mut next = self.settings.clone();
                next.default_js_mode = !next.default_js_mode;
                let new_val = next.default_js_mode;
                match self.persist_settings_change(next) {
                    Ok(()) => {
                        if !self.cli_overrides.js_mode {
                            self.default_js_mode = new_val;
                        }
                        self.refresh_settings_page_preserving_selection();
                        self.status_message =
                            i18n::strings(self.language).settings_saved.to_string();
                    }
                    Err(msg) => {
                        self.status_message = msg;
                    }
                }
            }
            5 => {
                // Video mode: None (auto) -> Drm -> Kitty -> Sixel -> Tct -> None.
                let modes: [Option<VideoMode>; 5] = [
                    None,
                    Some(VideoMode::Drm),
                    Some(VideoMode::Kitty),
                    Some(VideoMode::Sixel),
                    Some(VideoMode::Tct),
                ];
                let cur = modes
                    .iter()
                    .position(|&m| m == self.settings.video_mode)
                    .unwrap_or(0);
                let next_video = modes[(cur + 1) % modes.len()];
                let mut next = self.settings.clone();
                next.video_mode = next_video;
                match self.persist_settings_change(next) {
                    Ok(()) => {
                        self.refresh_settings_page_preserving_selection();
                        self.status_message =
                            i18n::strings(self.language).settings_saved.to_string();
                    }
                    Err(msg) => {
                        self.status_message = msg;
                    }
                }
            }
            _ => {}
        }
    }

    fn commit_settings_search_template(&mut self, raw: String) {
        let lang = self.language;
        let t = i18n::strings(lang);
        let cleaned = sanitize_inline(&raw).trim().to_owned();
        if let Err(err) = net::validate_search_template(&cleaned) {
            self.status_message = format!("{}: {}", t.err_prefix, err.localized(lang));
            return;
        }
        let mut next = self.settings.clone();
        next.search_template = cleaned;
        match self.persist_settings_change(next) {
            Ok(()) => {
                self.refresh_settings_page_preserving_selection();
                self.status_message = t.settings_saved.to_string();
            }
            Err(msg) => {
                self.status_message = msg;
            }
        }
    }

    fn activate_field(&mut self, form_idx: usize, field_idx: usize) {
        if self.is_on_settings_page() {
            self.activate_settings_field(field_idx);
            return;
        }
        enum Action {
            Edit(FieldEdit),
            Toggled(bool),
            RadioSelected,
            SelectCycled(String),
            Submit,
            JsClick {
                dom_id: String,
                status: String,
                was_submit: bool,
                had_password: bool,
            },
            JsSelect {
                dom_id: String,
                index: usize,
                label: String,
            },
            JsError(String),
            ButtonNeedsJs,
            FileUnsupported,
            Disabled,
            EmptySelect,
            Missing,
        }

        let lang = self.language;
        let t = i18n::strings(lang);
        let is_js_live = self.tab().js_mode
            && self
                .tab()
                .current_page()
                .is_some_and(|p| p.snapshot_id.is_some());

        let action = {
            let Some(page) = self.tab_mut().current_page_mut() else {
                return;
            };
            let Some(form) = page.forms.get_mut(form_idx) else {
                return;
            };
            let Some(field) = form.fields.get(field_idx) else {
                return;
            };

            if field.disabled {
                Action::Disabled
            } else if is_js_live && let Some(dom_id) = field.dom_id.clone() {
                match &field.kind {
                    FieldKind::Text | FieldKind::Password | FieldKind::TextArea => {
                        let is_password = matches!(field.kind, FieldKind::Password);
                        let initial = if is_password {
                            String::new()
                        } else {
                            field.value.clone()
                        };
                        let cursor = initial.chars().count();
                        Action::Edit(FieldEdit {
                            form: form_idx,
                            field: field_idx,
                            label: sanitize_inline(&field.label),
                            value: initial,
                            cursor,
                            is_password,
                        })
                    }
                    FieldKind::Checkbox { .. } => Action::JsClick {
                        dom_id,
                        status: t.status_toggling_field.to_string(),
                        was_submit: false,
                        had_password: false,
                    },
                    FieldKind::Radio { .. } => Action::JsClick {
                        dom_id,
                        status: t.status_selecting_option.to_string(),
                        was_submit: false,
                        had_password: false,
                    },
                    FieldKind::Select { options } => {
                        if options.is_empty() {
                            Action::EmptySelect
                        } else {
                            let cur = options
                                .iter()
                                .position(|o| o.value == field.value)
                                .unwrap_or(options.len().saturating_sub(1));
                            let next = (cur + 1) % options.len();
                            let next_label = sanitize_inline(&options[next].label);
                            Action::JsSelect {
                                dom_id,
                                index: next,
                                label: next_label,
                            }
                        }
                    }
                    FieldKind::Submit => {
                        let has_password = form
                            .fields
                            .iter()
                            .any(|f| !f.disabled && matches!(f.kind, FieldKind::Password));
                        if has_password && form.action.scheme() != "https" {
                            Action::JsError(
                                EngineError::Form(FormError::InsecurePasswordSubmit)
                                    .localized(lang),
                            )
                        } else {
                            Action::JsClick {
                                dom_id,
                                status: t.status_submitting_form.to_string(),
                                was_submit: true,
                                had_password: has_password,
                            }
                        }
                    }
                    FieldKind::Button => Action::JsClick {
                        dom_id,
                        status: t.status_clicking_button.to_string(),
                        was_submit: false,
                        had_password: false,
                    },
                    FieldKind::File => Action::FileUnsupported,
                    FieldKind::Hidden => Action::Missing,
                }
            } else {
                match &field.kind {
                    FieldKind::Text | FieldKind::Password | FieldKind::TextArea => {
                        let is_password = matches!(field.kind, FieldKind::Password);
                        Action::Edit(FieldEdit {
                            form: form_idx,
                            field: field_idx,
                            label: sanitize_inline(&field.label),
                            value: field.value.clone(),
                            cursor: field.value.chars().count(),
                            is_password,
                        })
                    }
                    FieldKind::Checkbox { .. } => {
                        if let FieldKind::Checkbox { checked } = &mut form.fields[field_idx].kind {
                            *checked = !*checked;
                            Action::Toggled(*checked)
                        } else {
                            Action::Missing
                        }
                    }
                    FieldKind::Radio { .. } => {
                        let radio_name = form.fields[field_idx].name.clone();
                        for (idx, f) in form.fields.iter_mut().enumerate() {
                            if let FieldKind::Radio { checked } = &mut f.kind {
                                if idx == field_idx {
                                    *checked = true;
                                } else if !radio_name.is_empty() && f.name == radio_name {
                                    *checked = false;
                                }
                            }
                        }
                        Action::RadioSelected
                    }
                    FieldKind::Select { options } => {
                        if options.is_empty() {
                            Action::EmptySelect
                        } else {
                            let cur = options
                                .iter()
                                .position(|o| o.value == field.value)
                                .unwrap_or(options.len().saturating_sub(1));
                            let next = (cur + 1) % options.len();
                            let next_val = options[next].value.clone();
                            let next_label = sanitize_inline(&options[next].label);
                            form.fields[field_idx].value = next_val;
                            Action::SelectCycled(next_label)
                        }
                    }
                    FieldKind::Submit => Action::Submit,
                    FieldKind::Button => Action::ButtonNeedsJs,
                    FieldKind::File => Action::FileUnsupported,
                    FieldKind::Hidden => Action::Missing,
                }
            }
        };

        match action {
            Action::Edit(edit) => {
                let is_pw = edit.is_password;
                self.field_edit = Some(edit);
                self.mode = Mode::EditingField;
                self.link_number_buf.clear();
                self.status_message = if is_pw {
                    t.status_editing_password.to_string()
                } else {
                    t.status_editing_field.to_string()
                };
            }
            Action::Toggled(checked) => {
                self.tab_mut().invalidate_layout();
                self.status_message = if checked {
                    t.status_field_checked.to_string()
                } else {
                    t.status_field_unchecked.to_string()
                };
            }
            Action::RadioSelected => {
                self.tab_mut().invalidate_layout();
                self.status_message = t.status_radio_selected.to_string();
            }
            Action::SelectCycled(label) => {
                self.tab_mut().invalidate_layout();
                self.status_message = i18n::fmt_selected_option(lang, &label);
            }
            Action::Submit => self.submit_form(form_idx, Some(field_idx)),
            Action::JsClick {
                dom_id,
                status,
                was_submit,
                had_password,
            } => self.start_js_interaction(JsAction::Click { dom_id }, status, was_submit, had_password),
            Action::JsSelect {
                dom_id,
                index,
                label,
            } => self.start_js_interaction(
                JsAction::SelectOption { dom_id, index },
                i18n::fmt_selecting_option_named(lang, &label),
                false,
                false,
            ),
            Action::JsError(msg) => {
                self.status_message = format!("{}: {}", t.err_prefix, sanitize_inline(&msg));
            }
            Action::ButtonNeedsJs => {
                self.status_message = t.status_button_needs_js.to_string();
            }
            Action::FileUnsupported => {
                self.status_message = t.status_file_upload_unsupported.to_string();
            }
            Action::Disabled => {
                self.status_message = t.status_field_disabled.to_string();
            }
            Action::EmptySelect => {
                self.status_message = t.status_empty_select.to_string();
            }
            Action::Missing => {}
        }
    }

    fn submit_form(&mut self, form_idx: usize, submit_field: Option<usize>) {
        let lang = self.language;
        let t = i18n::strings(lang);
        let built = {
            let Some(page) = self.tab().current_page() else {
                return;
            };
            let Some(form) = page.forms.get(form_idx) else {
                return;
            };
            let action_display = sanitize_inline(form.action.as_str());
            build_form_request(form, submit_field, &page.url).map(|req| (req, action_display))
        };

        let (request, action_display) = match built {
            Ok(pair) => pair,
            Err(err) => {
                self.status_message = format!("{}: {}", t.err_prefix, err.localized(lang));
                return;
            }
        };

        // Clear password fields from the stored page immediately after building the request
        // so plaintext passwords never remain in history.
        if let Some(page) = self.tab_mut().current_page_mut()
            && let Some(form) = page.forms.get_mut(form_idx)
        {
            let mut cleared = false;
            for field in &mut form.fields {
                if matches!(field.kind, FieldKind::Password) && !field.value.is_empty() {
                    field.value.clear();
                    cleared = true;
                }
            }
            if cleared {
                self.tab_mut().invalidate_layout();
            }
        }

        self.next_request_id += 1;
        let request_id = self.next_request_id;
        // Never expose a GET query string containing a password in address_bar or status.
        let display_url = if request.has_password {
            action_display
        } else {
            sanitize_inline(request.url.as_str())
        };

        let (tab_id, use_js) = {
            let tab = self.tab_mut();
            tab.active_request_id = Some(request_id);
            tab.loading = true;
            tab.address_bar = display_url.clone();
            (tab.id, tab.js_mode)
        };

        self.link_number_buf.clear();
        self.status_message = i18n::fmt_submitting_form_url(lang, &display_url);

        let engine = if use_js {
            Arc::clone(&self.js_engine)
        } else {
            Arc::clone(&self.static_engine)
        };
        let tx = self.tx.clone();
        let is_post = request.method == FormMethod::Post;
        thread::spawn(move || {
            let outcome = match engine.submit(&request) {
                Ok(page) => LoadOutcome::Page(page),
                Err(EngineError::Net(NetError::DownloadRequired(offer))) => {
                    LoadOutcome::Download(*offer)
                }
                Err(err) => LoadOutcome::EngineError(err),
            };
            let _ = tx.send(LoadResult {
                tab_id,
                request_id,
                replace_current: false,
                from_post: is_post,
                outcome,
            });
        });
    }

    pub fn open_help(&mut self) {
        let lang = self.language;
        let page = build_help_page(lang);
        let already_on_help = self
            .current_page()
            .is_some_and(|p| p.url.as_str() == HELP_PAGE_URL);
        {
            let tab = self.tab_mut();
            tab.active_request_id = None;
            tab.loading = false;
            if already_on_help {
                tab.replace_current_page(page);
            } else {
                tab.push_history_page(page);
            }
        }
        self.link_number_buf.clear();
        self.status_message = i18n::strings(lang).status_help_hint.to_string();
    }

    pub fn poll_loads(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            let Some(tab_idx) = self.tabs.iter().position(|t| t.id == msg.tab_id) else {
                // Tab was closed while the request was in flight.
                continue;
            };

            if self.tabs[tab_idx].active_request_id != Some(msg.request_id) {
                continue;
            }

            let lang = self.language;
            let t = i18n::strings(lang);
            let is_active = tab_idx == self.active_tab;
            self.tabs[tab_idx].loading = false;

            match msg.outcome {
                LoadOutcome::Page(page) => {
                    let history_err = if !msg.from_post {
                        self.record_persistent_history(&page.url, &page.title)
                    } else {
                        None
                    };
                    let reader_fallback = self.tabs[tab_idx].reader_mode
                        && page.reader_blocks.is_none()
                        && matches!(page.url.scheme(), "http" | "https");
                    let display_title = if msg.replace_current {
                        self.tabs[tab_idx].replace_current_page(page)
                    } else {
                        self.tabs[tab_idx].push_history_page_with_post(page, msg.from_post)
                    };
                    if is_active {
                        self.link_number_buf.clear();
                        if let Some(warn) = self.startup_warning.take() {
                            self.status_message = warn;
                        } else if let Some(err) = history_err {
                            self.status_message = err;
                        } else if reader_fallback {
                            self.status_message =
                                i18n::fmt_reader_fallback_title(lang, &display_title);
                        } else {
                            self.status_message = i18n::fmt_loaded(lang, &display_title);
                        }
                    } else if let Some(err) = history_err {
                        self.status_message = err;
                    } else {
                        self.status_message =
                            i18n::fmt_tab_loaded(lang, tab_idx + 1, &display_title);
                    }
                }
                LoadOutcome::YoutubeResults { query, videos } => {
                    let page = youtube::build_results_page(&query, &videos, lang);
                    let history_err = self.record_persistent_history(&page.url, &page.title);
                    let display_title = self.tabs[tab_idx].push_history_page(page);
                    if is_active {
                        self.link_number_buf.clear();
                        if let Some(err) = history_err {
                            self.status_message = err;
                        } else {
                            self.status_message = i18n::fmt_loaded(lang, &display_title);
                        }
                    } else if let Some(err) = history_err {
                        self.status_message = err;
                    } else {
                        self.status_message =
                            i18n::fmt_tab_loaded(lang, tab_idx + 1, &display_title);
                    }
                }
                LoadOutcome::JsUpdated {
                    page,
                    was_submit,
                    had_password,
                } => {
                    let prev_url = self.tabs[tab_idx].current_page().map(|p| p.url.clone());
                    let navigated = prev_url.as_ref().is_some_and(|u| u != &page.url);
                    let history_err = if navigated && !was_submit && !had_password {
                        self.record_persistent_history(&page.url, &page.title)
                    } else {
                        None
                    };
                    let display_title = if navigated {
                        self.tabs[tab_idx].push_history_page_with_post(page, was_submit)
                    } else {
                        self.tabs[tab_idx].replace_current_page_preserving_scroll(page)
                    };
                    if is_active {
                        self.link_number_buf.clear();
                        if let Some(err) = history_err {
                            self.status_message = err;
                        } else if navigated {
                            self.status_message = i18n::fmt_loaded(lang, &display_title);
                        } else {
                            self.status_message = i18n::fmt_updated(lang, &display_title);
                        }
                    } else if let Some(err) = history_err {
                        self.status_message = err;
                    } else {
                        self.status_message =
                            i18n::fmt_tab_updated(lang, tab_idx + 1, &display_title);
                    }
                }
                LoadOutcome::JsStale { page, reason } => {
                    self.tabs[tab_idx].replace_current_page_preserving_scroll(page);
                    if is_active {
                        self.link_number_buf.clear();
                        self.status_message = i18n::fmt_js_stale(lang, &reason);
                    } else {
                        self.status_message = i18n::fmt_tab_js_stale(lang, tab_idx + 1, &reason);
                    }
                }
                LoadOutcome::Download(offer) => {
                    self.tabs[tab_idx].sync_address_bar_to_current_page();
                    self.prompt_download(offer);
                }
                LoadOutcome::EngineError(err) => {
                    self.tabs[tab_idx].sync_address_bar_to_current_page();
                    let clean_err = err.localized(lang);
                    if is_active {
                        self.status_message = format!("{}: {clean_err}", t.err_prefix);
                    } else {
                        self.status_message = i18n::fmt_tab_error(lang, tab_idx + 1, &clean_err);
                    }
                }
                LoadOutcome::YoutubeError(err) => {
                    self.tabs[tab_idx].sync_address_bar_to_current_page();
                    let clean_err = err.localized(lang);
                    if is_active {
                        self.status_message = format!("{}: {clean_err}", t.err_prefix);
                    } else {
                        self.status_message = i18n::fmt_tab_error(lang, tab_idx + 1, &clean_err);
                    }
                }
            }
        }

        while let Ok(ev) = self.download_rx.try_recv() {
            let lang = self.language;
            let t = i18n::strings(lang);
            match ev {
                DownloadEvent::ProbeReady(Ok(offer)) => self.prompt_download(offer),
                DownloadEvent::ProbeReady(Err(err)) => {
                    self.status_message =
                        format!("{}: {}", t.err_download_prefix, err.localized(lang));
                }
                DownloadEvent::Progress {
                    id,
                    downloaded,
                    total,
                } => {
                    if let Some(ref mut dl) = self.active_download
                        && dl.id == id
                    {
                        dl.downloaded = downloaded;
                        dl.total = total;
                    }
                }
                DownloadEvent::Finished { id, path, bytes } => {
                    if self.active_download.as_ref().is_some_and(|dl| dl.id == id) {
                        self.active_download = None;
                    }
                    self.status_message = i18n::fmt_downloaded(
                        lang,
                        &sanitize_inline(&path.display().to_string()),
                        &net::format_byte_size(bytes),
                    );
                }
                DownloadEvent::Cancelled { id, filename } => {
                    if self.active_download.as_ref().is_some_and(|dl| dl.id == id) {
                        self.active_download = None;
                    }
                    self.status_message =
                        i18n::fmt_download_cancelled_name(lang, &sanitize_inline(&filename));
                }
                DownloadEvent::Failed { id, error } => {
                    if self.active_download.as_ref().is_some_and(|dl| dl.id == id) {
                        self.active_download = None;
                    }
                    self.status_message =
                        format!("{}: {}", t.err_download_prefix, error.localized(lang));
                }
            }
        }

        if self.image_manager.poll() {
            self.image_layout_gen = self.image_layout_gen.wrapping_add(1);
        }
    }

    pub fn go_back(&mut self) {
        let lang = self.language;
        let can_back = self.tab().history_index.is_some_and(|idx| idx > 0);
        if !can_back {
            self.status_message = i18n::strings(lang).status_no_prev_history.to_string();
            return;
        }

        let restored = {
            let tab = self.tab_mut();
            tab.save_current_position();
            tab.active_request_id = None;
            tab.loading = false;
            tab.history_index = tab.history_index.map(|i| i - 1);
            tab.restore_current_entry()
        };
        self.link_number_buf.clear();
        if let Some((title, from_post)) = restored {
            self.status_message = i18n::fmt_history_entry(lang, &title, from_post);
        }
    }

    pub fn go_forward(&mut self) {
        let lang = self.language;
        let can_forward = self
            .tab()
            .history_index
            .is_some_and(|idx| idx + 1 < self.tab().history.len());
        if !can_forward {
            self.status_message = i18n::strings(lang).status_no_next_history.to_string();
            return;
        }

        let restored = {
            let tab = self.tab_mut();
            tab.save_current_position();
            tab.active_request_id = None;
            tab.loading = false;
            tab.history_index = tab.history_index.map(|i| i + 1);
            tab.restore_current_entry()
        };
        self.link_number_buf.clear();
        if let Some((title, from_post)) = restored {
            self.status_message = i18n::fmt_history_entry(lang, &title, from_post);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.cancel_active_download_for_exit();
            self.should_quit = true;
            return;
        }

        match self.mode {
            Mode::Normal => self.handle_normal_key(key),
            Mode::EditingAddress => self.handle_editing_key(key),
            Mode::EditingField => self.handle_field_editing_key(key),
            Mode::Searching => self.handle_searching_key(key),
            Mode::Confirming => self.handle_confirming_key(key),
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if !self.mouse_capture {
            return;
        }

        match mouse.kind {
            MouseEventKind::ScrollDown => {
                if self.mode == Mode::Normal {
                    let max_scroll = self.tab().total_lines.saturating_sub(self.viewport_height);
                    let tab = self.tab_mut();
                    tab.scroll = tab.scroll.saturating_add(MOUSE_SCROLL_LINES).min(max_scroll);
                }
            }
            MouseEventKind::ScrollUp => {
                if self.mode == Mode::Normal {
                    let tab = self.tab_mut();
                    tab.scroll = tab.scroll.saturating_sub(MOUSE_SCROLL_LINES);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.hit_map.tab_bar_y == Some(mouse.row)
                    && let Some(&(_, _, tab_idx)) = self
                        .hit_map
                        .tab_ranges
                        .iter()
                        .find(|&&(start, end, _)| mouse.column >= start && mouse.column < end)
                {
                    if tab_idx < self.tabs.len() {
                        if self.mode != Mode::Normal {
                            self.mode = Mode::Normal;
                            self.field_edit = None;
                        }
                        self.active_tab = tab_idx;
                        self.link_number_buf.clear();
                        if self.images_enabled() && !self.images_is_kitty() {
                            self.needs_graphics_clear = true;
                        }
                        self.status_message = i18n::fmt_switched_tab(
                            self.language,
                            self.active_tab + 1,
                            self.tabs.len(),
                        );
                    }
                    return;
                }

                if self.mode != Mode::Normal {
                    return;
                }

                let cx = self.hit_map.content_x;
                let cy = self.hit_map.content_y;
                let cw = self.hit_map.content_width;
                let ch = self.hit_map.content_height;

                if mouse.column >= cx
                    && mouse.column < cx.saturating_add(cw)
                    && mouse.row >= cy
                    && mouse.row < cy.saturating_add(ch)
                {
                    let rel_row = (mouse.row - cy) as usize;
                    let rel_col = (mouse.column - cx) as usize;
                    let line_idx = self.tab().scroll.saturating_add(rel_row);
                    let clicked = self.tab().cached_layout.as_ref().and_then(|c| {
                        let target_idx = c.layout.target_at(line_idx, rel_col)?;
                        let target = c.layout.targets.get(target_idx)?.clone();
                        Some((target_idx, target))
                    });
                    if let Some((target_idx, target)) = clicked {
                        self.tab_mut().selected_target = Some(target_idx);
                        self.open_target(&target);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn toggle_reader_mode(&mut self) {
        let (enabled, has_page, has_reader_blocks) = {
            let tab = self.tab_mut();
            tab.reader_mode = !tab.reader_mode;
            tab.invalidate_layout();
            tab.selected_target = None;
            tab.scroll = 0;
            let page = tab.current_page();
            (
                tab.reader_mode,
                page.is_some(),
                page.is_some_and(|p| p.reader_blocks.is_some()),
            )
        };
        self.link_number_buf.clear();
        if self.images_enabled() && !self.images_is_kitty() {
            self.needs_graphics_clear = true;
        }

        let t = i18n::strings(self.language);
        if !enabled {
            self.status_message = t.status_reader_off.to_string();
        } else if has_page && !has_reader_blocks {
            self.status_message = t.status_reader_fallback.to_string();
        } else {
            self.status_message = t.status_reader_on.to_string();
        }
    }

    pub fn toggle_mouse_capture(&mut self) {
        self.mouse_capture = !self.mouse_capture;
        let t = i18n::strings(self.language);
        if self.mouse_capture {
            self.status_message = t.status_mouse_on.to_string();
        } else {
            self.status_message = t.status_mouse_off.to_string();
        }
    }

    fn start_search(&mut self) {
        self.mode = Mode::Searching;
        self.search_input = self.tab().search_query.clone().unwrap_or_default();
        self.search_cursor = self.search_input.chars().count();
        self.link_number_buf.clear();
        self.status_message = i18n::strings(self.language).status_search_start.to_string();
    }

    fn clear_search(&mut self) {
        self.tab_mut().clear_search_state();
        self.status_message = i18n::strings(self.language).status_search_ended.to_string();
    }

    fn ensure_search_up_to_date(&mut self) {
        let width = self
            .tab()
            .cached_layout
            .as_ref()
            .map_or(80, |c| c.width);
        let _ = self.ensure_layout(width);
    }

    fn commit_search(&mut self) {
        self.mode = Mode::Normal;
        if self.search_input.is_empty() {
            self.clear_search();
            return;
        }

        let query = self.search_input.clone();
        {
            let tab = self.tab_mut();
            tab.search_query = Some(query.clone());
            tab.search_cache_key = None;
        }
        self.ensure_search_up_to_date();

        let first_idx = {
            let tab = self.tab();
            if tab.search_matches.is_empty() {
                None
            } else {
                Some(
                    tab.search_matches
                        .iter()
                        .position(|m| m.first_line >= tab.scroll)
                        .unwrap_or(0),
                )
            }
        };

        match first_idx {
            Some(idx) => self.jump_to_search_match(idx),
            None => {
                self.tab_mut().search_match_index = None;
                self.status_message =
                    i18n::fmt_search_no_matches(self.language, &sanitize_inline(&query));
            }
        }
    }

    fn search_next(&mut self) {
        let lang = self.language;
        let Some(query) = self.tab().search_query.clone() else {
            self.status_message = i18n::strings(lang).status_no_active_search.to_string();
            return;
        };
        self.ensure_search_up_to_date();
        let count = self.tab().search_matches.len();
        if count == 0 {
            self.status_message = i18n::fmt_search_no_matches(lang, &sanitize_inline(&query));
            return;
        }
        let next = match self.tab().search_match_index {
            Some(i) => (i + 1) % count,
            None => 0,
        };
        self.jump_to_search_match(next);
    }

    fn search_prev(&mut self) {
        let lang = self.language;
        let Some(query) = self.tab().search_query.clone() else {
            self.status_message = i18n::strings(lang).status_no_active_search.to_string();
            return;
        };
        self.ensure_search_up_to_date();
        let count = self.tab().search_matches.len();
        if count == 0 {
            self.status_message = i18n::fmt_search_no_matches(lang, &sanitize_inline(&query));
            return;
        }
        let prev = match self.tab().search_match_index {
            Some(0) | None => count - 1,
            Some(i) => i - 1,
        };
        self.jump_to_search_match(prev);
    }

    fn jump_to_search_match(&mut self, idx: usize) {
        let viewport_height = self.viewport_height;
        let (count, query) = {
            let tab = self.tab_mut();
            let count = tab.search_matches.len();
            let Some(m) = tab.search_matches.get(idx) else {
                return;
            };
            let line = m.first_line;
            let total_lines = tab
                .cached_layout
                .as_ref()
                .map_or(tab.total_lines, |c| c.layout.lines.len());
            let max_scroll = total_lines.saturating_sub(viewport_height);
            if line < tab.scroll || line >= tab.scroll.saturating_add(viewport_height) {
                tab.scroll = line.min(max_scroll);
            }
            tab.search_match_index = Some(idx);
            (count, tab.search_query.clone().unwrap_or_default())
        };

        self.status_message =
            i18n::fmt_search_match(self.language, idx + 1, count, &sanitize_inline(&query));
    }

    fn handle_searching_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.clear_search();
            }
            KeyCode::Enter => self.commit_search(),
            _ => edit_line_key(&mut self.search_input, &mut self.search_cursor, key),
        }
    }

    fn handle_confirming_key(&mut self, key: KeyEvent) {
        let lang = self.language;
        let t = i18n::strings(lang);
        match key.code {
            KeyCode::Char(c) if i18n::is_confirm_yes(lang, c) => {
                self.mode = Mode::Normal;
                let Some(action) = self.pending_confirm.take() else {
                    return;
                };
                match action {
                    ConfirmAction::ClearHistory => self.clear_history_confirmed(),
                    ConfirmAction::Download(offer) => self.start_download(offer),
                }
            }
            KeyCode::Char(c) if i18n::is_confirm_no(lang, c) => {
                self.mode = Mode::Normal;
                match self.pending_confirm.take() {
                    Some(ConfirmAction::ClearHistory) => {
                        self.status_message = t.status_clear_history_cancelled.to_string();
                    }
                    Some(ConfirmAction::Download(_)) => {
                        self.status_message = t.status_download_cancelled.to_string();
                    }
                    None => {}
                }
            }
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                match self.pending_confirm.take() {
                    Some(ConfirmAction::ClearHistory) => {
                        self.status_message = t.status_clear_history_cancelled.to_string();
                    }
                    Some(ConfirmAction::Download(_)) => {
                        self.status_message = t.status_download_cancelled.to_string();
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        let max_scroll = self.tab().total_lines.saturating_sub(self.viewport_height);
        let page_step = self.viewport_height.saturating_sub(1).max(1);

        match key.code {
            KeyCode::Char('q') => {
                self.cancel_active_download_for_exit();
                self.should_quit = true;
            }
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Char('S') => self.open_settings(),
            KeyCode::Char('J') => self.toggle_js_mode(),
            KeyCode::Char('r') => self.toggle_reader_mode(),
            KeyCode::Char('i') => self.toggle_images(),
            KeyCode::Char('m') => self.toggle_mouse_capture(),
            KeyCode::Char('f') => self.start_search(),
            KeyCode::Char('n') => self.search_next(),
            KeyCode::Char('N') => self.search_prev(),
            KeyCode::Char('t') => self.new_tab(),
            KeyCode::Char('x') => self.close_tab(),
            KeyCode::Char('[') => self.prev_tab(),
            KeyCode::Char(']') => self.next_tab(),
            KeyCode::Char('b') => self.add_bookmark(),
            KeyCode::Char('B') => self.open_bookmarks(),
            KeyCode::Char('d') => self.delete_selected_bookmark(),
            KeyCode::Char('H') => self.open_history(),
            KeyCode::Char('c') => self.request_clear_history(),
            KeyCode::Char('D') => self.download_selected_target(),
            KeyCode::Char('X') => self.cancel_active_download(),
            KeyCode::Char('g') | KeyCode::Char('/') => {
                self.mode = Mode::EditingAddress;
                self.address_input = self.tab().address_bar.clone();
                self.address_cursor = self.address_input.chars().count();
                if let Some(ref path) = self.bookmarks_path
                    && let Ok(list) = storage::load_bookmarks(path)
                {
                    self.bookmarks_cache = list;
                }
                self.update_address_suggestions();
                self.link_number_buf.clear();
                self.status_message = i18n::strings(self.language)
                    .status_edit_address_hint
                    .to_string();
            }
            KeyCode::Tab => self.select_next_target(),
            KeyCode::BackTab => self.select_prev_target(),
            KeyCode::Enter => self.activate_target(),
            KeyCode::Esc => {
                if !self.link_number_buf.is_empty() {
                    self.link_number_buf.clear();
                    self.status_message = i18n::strings(self.language)
                        .status_link_num_cleared
                        .to_string();
                } else if self.tab().search_query.is_some() {
                    self.clear_search();
                } else {
                    self.tab_mut().selected_target = None;
                }
            }
            KeyCode::Char(c) if c.is_ascii_digit() => {
                if self.link_number_buf.len() < MAX_LINK_NUMBER_DIGITS {
                    self.link_number_buf.push(c);
                    self.status_message =
                        i18n::fmt_link_number_buf(self.language, &self.link_number_buf);
                }
            }
            KeyCode::Backspace => {
                if !self.link_number_buf.is_empty() {
                    self.link_number_buf.pop();
                    if self.link_number_buf.is_empty() {
                        self.status_message = i18n::strings(self.language)
                            .status_link_num_cleared
                            .to_string();
                    } else {
                        self.status_message =
                            i18n::fmt_link_number_buf(self.language, &self.link_number_buf);
                    }
                } else {
                    self.go_back();
                }
            }
            KeyCode::Char('h') | KeyCode::Left => self.go_back(),
            KeyCode::Char('l') | KeyCode::Right => self.go_forward(),
            KeyCode::Char('j') | KeyCode::Down => {
                let tab = self.tab_mut();
                tab.scroll = (tab.scroll + 1).min(max_scroll);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let tab = self.tab_mut();
                tab.scroll = tab.scroll.saturating_sub(1);
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                let tab = self.tab_mut();
                tab.scroll = tab.scroll.saturating_add(page_step).min(max_scroll);
            }
            KeyCode::PageUp => {
                let tab = self.tab_mut();
                tab.scroll = tab.scroll.saturating_sub(page_step);
            }
            KeyCode::Home => {
                self.tab_mut().scroll = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.tab_mut().scroll = max_scroll;
            }
            _ => {}
        }
    }

    fn select_next_target(&mut self) {
        let lang = self.language;
        let next = {
            let tab = self.tab();
            let Some(targets) = tab.cached_layout.as_ref().map(|c| &c.layout.targets) else {
                self.status_message = i18n::strings(lang).status_no_links.to_string();
                return;
            };
            let count = targets.len();
            if count == 0 {
                self.status_message = i18n::strings(lang).status_no_links.to_string();
                return;
            }

            match tab.selected_target {
                Some(i) => (i + 1) % count,
                None => targets
                    .iter()
                    .position(|t| t.line != usize::MAX && t.line >= tab.scroll)
                    .unwrap_or(0),
            }
        };
        self.focus_target(next);
    }

    fn select_prev_target(&mut self) {
        let lang = self.language;
        let viewport_height = self.viewport_height;
        let prev = {
            let tab = self.tab();
            let Some(targets) = tab.cached_layout.as_ref().map(|c| &c.layout.targets) else {
                self.status_message = i18n::strings(lang).status_no_links.to_string();
                return;
            };
            let count = targets.len();
            if count == 0 {
                self.status_message = i18n::strings(lang).status_no_links.to_string();
                return;
            }

            let viewport_bottom = tab.scroll.saturating_add(viewport_height.saturating_sub(1));
            match tab.selected_target {
                Some(0) => count - 1,
                Some(i) => i - 1,
                None => targets
                    .iter()
                    .rposition(|t| t.line != usize::MAX && t.line <= viewport_bottom)
                    .unwrap_or(count - 1),
            }
        };
        self.focus_target(prev);
    }

    fn focus_target(&mut self, idx: usize) {
        self.link_number_buf.clear();
        let viewport_height = self.viewport_height;
        let lang = self.language;

        let target = {
            let tab = self.tab_mut();
            tab.selected_target = Some(idx);
            let Some(target) = tab
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.get(idx))
                .cloned()
            else {
                return;
            };

            if target.line != usize::MAX {
                if target.line < tab.scroll {
                    tab.scroll = target.line;
                } else if target.line >= tab.scroll + viewport_height {
                    tab.scroll = target.line.saturating_sub(viewport_height.saturating_sub(1));
                }
            }
            target
        };

        self.status_message = match target.kind {
            TargetKind::Link => {
                i18n::fmt_focus_link(lang, target.number, &sanitize_inline(target.url.as_str()))
            }
            TargetKind::Image => {
                i18n::fmt_focus_image(lang, target.number, &sanitize_inline(target.url.as_str()))
            }
            TargetKind::Field { .. } => {
                i18n::fmt_focus_field(lang, target.number, &sanitize_inline(&target.label))
            }
            TargetKind::Clickable => {
                i18n::fmt_focus_clickable(lang, target.number, &sanitize_inline(&target.label))
            }
        };
    }

    fn activate_target(&mut self) {
        if !self.link_number_buf.is_empty() {
            let raw = std::mem::take(&mut self.link_number_buf);
            let Ok(number) = raw.parse::<usize>() else {
                self.status_message = i18n::fmt_invalid_link_num(self.language, &raw);
                return;
            };
            let target = self
                .tab()
                .cached_layout
                .as_ref()
                .and_then(|c| c.layout.targets.iter().find(|t| t.number == number))
                .cloned();
            match target {
                Some(t) => self.open_target(&t),
                None => {
                    self.status_message = i18n::fmt_link_not_found(self.language, number);
                }
            }
            return;
        }

        if let Some(idx) = self.tab().selected_target {
            let target = self
                .tab()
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
        let lang = self.language;
        let t = i18n::strings(lang);
        let char_len = self.address_input.chars().count();
        self.address_cursor = self.address_cursor.min(char_len);

        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.address_suggestions.clear();
                self.suggestion_index = None;
                self.status_message = t.status_edit_address_cancelled.to_string();
            }
            KeyCode::Tab | KeyCode::Down => {
                self.cycle_address_suggestion(true);
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.cycle_address_suggestion(false);
            }
            KeyCode::Enter => {
                if let Some(query) = parse_yt_command(&self.address_input).map(str::to_owned) {
                    if query.is_empty() {
                        self.status_message = t.status_yt_empty.to_string();
                    } else {
                        self.mode = Mode::Normal;
                        self.address_suggestions.clear();
                        self.suggestion_index = None;
                        self.start_youtube_search(query);
                    }
                } else {
                    match net::parse_address_or_search_with_default(
                        &self.address_input,
                        Some(&self.settings.search_template),
                    ) {
                        Ok(url) => {
                            self.mode = Mode::Normal;
                            self.address_suggestions.clear();
                            self.suggestion_index = None;
                            self.open_url(url);
                        }
                        Err(err) => {
                            self.status_message =
                                format!("{}: {}", t.err_prefix, err.localized(lang));
                        }
                    }
                }
            }
            KeyCode::Left => {
                self.address_cursor = self.address_cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                self.address_cursor = (self.address_cursor + 1).min(char_len);
            }
            KeyCode::Home => {
                self.address_cursor = 0;
            }
            KeyCode::End => {
                self.address_cursor = char_len;
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.address_cursor = 0;
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.address_cursor = char_len;
            }
            KeyCode::Backspace => {
                if self.address_cursor > 0 {
                    let remove_idx = self.address_cursor - 1;
                    let byte_idx = char_to_byte_idx(&self.address_input, remove_idx);
                    self.address_input.remove(byte_idx);
                    self.address_cursor = remove_idx;
                    self.update_address_suggestions();
                }
            }
            KeyCode::Delete => {
                self.address_input.clear();
                self.address_cursor = 0;
                self.update_address_suggestions();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.address_input.clear();
                self.address_cursor = 0;
                self.update_address_suggestions();
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                let byte_idx = char_to_byte_idx(&self.address_input, self.address_cursor);
                self.address_input.insert(byte_idx, c);
                self.address_cursor += 1;
                self.update_address_suggestions();
            }
            _ => {}
        }
    }

    fn handle_field_editing_key(&mut self, key: KeyEvent) {
        let lang = self.language;
        let t = i18n::strings(lang);
        match key.code {
            KeyCode::Esc => {
                self.field_edit = None;
                self.mode = Mode::Normal;
                self.status_message = t.status_edit_field_cancelled.to_string();
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                let Some(edit) = self.field_edit.take() else {
                    return;
                };

                if self.is_on_settings_page() {
                    self.commit_settings_search_template(edit.value);
                    return;
                }

                let js_dispatch = {
                    let tab = self.tab();
                    if tab.js_mode
                        && let Some(page) = tab.current_page()
                        && page.snapshot_id.is_some()
                        && let Some(form) = page.forms.get(edit.form)
                        && let Some(field) = form.fields.get(edit.field)
                        && let Some(dom_id) = field.dom_id.clone()
                    {
                        let should_auto_submit =
                            !form.is_implicit && is_sole_text_input(form, edit.field);
                        let form_has_password = form
                            .fields
                            .iter()
                            .any(|f| !f.disabled && matches!(f.kind, FieldKind::Password));
                        let insecure_submit = should_auto_submit
                            && form_has_password
                            && form.action.scheme() != "https";
                        Some((dom_id, should_auto_submit, form_has_password, insecure_submit))
                    } else {
                        None
                    }
                };

                if let Some((dom_id, should_auto_submit, form_has_password, insecure_submit)) =
                    js_dispatch
                {
                    if insecure_submit {
                        self.status_message = format!(
                            "{}: {}",
                            t.err_prefix,
                            EngineError::Form(FormError::InsecurePasswordSubmit).localized(lang)
                        );
                        return;
                    }
                    let status = if edit.is_password {
                        t.status_typing_password.to_string()
                    } else if should_auto_submit {
                        t.status_submitting_form.to_string()
                    } else {
                        t.status_typing_field.to_string()
                    };
                    self.start_js_interaction(
                        JsAction::TypeText {
                            dom_id,
                            text: edit.value,
                            is_password: edit.is_password,
                            submit_enter: should_auto_submit,
                        },
                        status,
                        should_auto_submit,
                        form_has_password || edit.is_password,
                    );
                    return;
                }

                let should_auto_submit = {
                    let Some(page) = self.tab_mut().current_page_mut() else {
                        return;
                    };
                    let Some(form) = page.forms.get_mut(edit.form) else {
                        return;
                    };
                    if let Some(field) = form.fields.get_mut(edit.field) {
                        field.value = edit.value;
                    }
                    !form.is_implicit && is_sole_text_input(form, edit.field)
                };
                self.tab_mut().invalidate_layout();

                if should_auto_submit {
                    self.submit_form(edit.form, None);
                } else {
                    self.status_message = t.status_field_updated.to_string();
                }
            }
            _ => {
                let Some(edit) = self.field_edit.as_mut() else {
                    self.mode = Mode::Normal;
                    return;
                };
                edit_line_key(&mut edit.value, &mut edit.cursor, key);
            }
        }
    }
}

fn edit_line_key(buf: &mut String, cursor: &mut usize, key: KeyEvent) {
    let char_len = buf.chars().count();
    *cursor = (*cursor).min(char_len);

    match key.code {
        KeyCode::Left => *cursor = cursor.saturating_sub(1),
        KeyCode::Right => *cursor = (*cursor + 1).min(char_len),
        KeyCode::Home => *cursor = 0,
        KeyCode::End => *cursor = char_len,
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => *cursor = 0,
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => *cursor = char_len,
        KeyCode::Backspace => {
            if *cursor > 0 {
                let remove_idx = *cursor - 1;
                let byte_idx = char_to_byte_idx(buf, remove_idx);
                buf.remove(byte_idx);
                *cursor = remove_idx;
            }
        }
        KeyCode::Delete => {
            buf.clear();
            *cursor = 0;
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            buf.clear();
            *cursor = 0;
        }
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            let byte_idx = char_to_byte_idx(buf, *cursor);
            buf.insert(byte_idx, c);
            *cursor += 1;
        }
        _ => {}
    }
}

fn is_sole_text_input(form: &Form, field_idx: usize) -> bool {
    let Some(field) = form.fields.get(field_idx) else {
        return false;
    };
    if !matches!(field.kind, FieldKind::Text | FieldKind::Password) {
        return false;
    }
    form.fields
        .iter()
        .filter(|f| !f.disabled && matches!(f.kind, FieldKind::Text | FieldKind::Password))
        .count()
        == 1
}

fn match_suggestion_rank(query_lower: &str, url: &str, title: &str) -> Option<u8> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let url_lower = url.to_lowercase();
    let stripped = url_lower
        .strip_prefix("https://")
        .or_else(|| url_lower.strip_prefix("http://"))
        .unwrap_or(&url_lower);
    let no_www = stripped.strip_prefix("www.").unwrap_or(stripped);

    if url_lower.starts_with(query_lower)
        || stripped.starts_with(query_lower)
        || no_www.starts_with(query_lower)
    {
        return Some(0);
    }
    if url_lower.contains(query_lower) {
        return Some(1);
    }
    if title.to_lowercase().contains(query_lower) {
        return Some(2);
    }
    None
}

fn build_help_page(lang: Language) -> Page {
    let t = i18n::strings(lang);
    let url = Url::parse(HELP_PAGE_URL).expect("valid static help URL");
    let items = i18n::help_items(lang);
    let mut blocks = Vec::with_capacity(items.len() + 1);
    blocks.push(Block::Heading {
        level: 1,
        spans: vec![Span::Text(t.help_heading.to_owned())],
    });
    for (keys, desc) in items {
        blocks.push(Block::ListItem {
            depth: 0,
            marker: "•".to_owned(),
            spans: vec![Span::Text(format!("{keys} — {desc}"))],
        });
    }
    Page {
        url,
        title: t.help_title.to_owned(),
        blocks,
        reader_blocks: None,
        forms: Vec::new(),
        snapshot_id: None,
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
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
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_bookmarks_file(name: &str) -> PathBuf {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "termweb-app-test-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("bookmarks")
    }

    struct DummyEngine;
    impl Engine for DummyEngine {
        fn load(&self, url: &Url) -> Result<Page, EngineError> {
            Ok(Page {
                url: url.clone(),
                title: url.to_string(),
                blocks: vec![Block::Preformatted("ok".to_string())],
                reader_blocks: None,
                forms: Vec::new(),
        snapshot_id: None,
            })
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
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
            reader_blocks: None,
            forms: Vec::new(),
        snapshot_id: None,
        }
    }

    #[test]
    fn late_response_does_not_overwrite_newer_page() {
        let mut app = App::new(Arc::new(DummyEngine));
        let url_old = Url::parse("https://old.example/").unwrap();
        let url_new = Url::parse("https://new.example/").unwrap();
        let tab_id = app.tab().id;

        app.tab_mut().active_request_id = Some(2);
        app.tab_mut().loading = true;

        app.tx
            .send(LoadResult {
                tab_id,
                request_id: 2,
                replace_current: false,
                from_post: false,
                outcome: LoadOutcome::Page(Page {
                    url: url_new.clone(),
                    title: "new".to_string(),
                    blocks: vec![Block::Preformatted("new body".to_string())],
                    reader_blocks: None,
                    forms: Vec::new(),
        snapshot_id: None,
                }),
            })
            .unwrap();
        app.tx
            .send(LoadResult {
                tab_id,
                request_id: 1,
                replace_current: false,
                from_post: false,
                outcome: LoadOutcome::Page(Page {
                    url: url_old,
                    title: "old".to_string(),
                    blocks: vec![Block::Preformatted("old body".to_string())],
                    reader_blocks: None,
                    forms: Vec::new(),
        snapshot_id: None,
                }),
            })
            .unwrap();

        app.poll_loads();

        assert!(!app.loading());
        assert_eq!(app.current_page().unwrap().url, url_new);
        assert_eq!(app.current_page().unwrap().title, "new");
    }

    #[test]
    fn load_error_restores_address_bar_to_current_page() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut()
            .push_history_page(sample_page("https://good.example/", "Good"));
        let tab_id = app.tab().id;

        app.tab_mut().active_request_id = Some(1);
        app.tab_mut().loading = true;
        app.tab_mut().address_bar = "https://broken.example/".to_string();

        app.tx
            .send(LoadResult {
                tab_id,
                request_id: 1,
                replace_current: false,
                from_post: false,
                outcome: LoadOutcome::EngineError(EngineError::Browser("timeout".to_string())),
            })
            .unwrap();

        app.poll_loads();
        assert!(!app.loading());
        assert_eq!(app.address_bar(), "https://good.example/");
        assert!(app.status_message.contains("timeout"));
    }

    #[test]
    fn address_bar_editing_supports_cursor_movement_and_utf8() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.mode, Mode::EditingAddress);

        for c in "aśćd".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(app.address_input, "aśćd");
        assert_eq!(app.address_cursor, 4);

        // Move left twice (between ś and ć), insert 'X'.
        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.address_cursor, 2);
        app.handle_key(key(KeyCode::Char('X')));
        assert_eq!(app.address_input, "aśXćd");
        assert_eq!(app.address_cursor, 3);

        // Backspace removes 'X' before cursor.
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.address_input, "aśćd");
        assert_eq!(app.address_cursor, 2);

        // Home / End and Ctrl+A / Ctrl+E.
        app.handle_key(key(KeyCode::Home));
        assert_eq!(app.address_cursor, 0);
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.address_input, "0aśćd");

        app.handle_key(ctrl_key('e'));
        assert_eq!(app.address_cursor, 5);
        app.handle_key(ctrl_key('a'));
        assert_eq!(app.address_cursor, 0);

        // Delete clears the entire field from any cursor position.
        app.handle_key(key(KeyCode::Right));
        app.handle_key(key(KeyCode::Delete));
        assert!(app.address_input.is_empty());
        assert_eq!(app.address_cursor, 0);

        // Ctrl+U also clears the entire field.
        for c in "https://example.com".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(ctrl_key('u'));
        assert!(app.address_input.is_empty());
        assert_eq!(app.address_cursor, 0);
    }

    #[test]
    fn key_repeat_scrolls_and_moves_cursor() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut().total_lines = 10;
        app.viewport_height = 3;

        let mut repeat_j = key(KeyCode::Char('j'));
        repeat_j.kind = KeyEventKind::Repeat;
        app.handle_key(repeat_j);
        assert_eq!(app.scroll(), 1);
    }

    #[test]
    fn tab_and_shift_tab_select_targets_and_scroll_into_view() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/", "Start"));
        app.viewport_height = 3;
        app.ensure_layout(40);

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target(), Some(0));
        assert_eq!(app.scroll(), 0);

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target(), Some(1));
        assert!(app.scroll() > 0);

        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.selected_target(), Some(0));
        assert_eq!(app.scroll(), 0);
    }

    #[test]
    fn numeric_jump_and_image_target_handling() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/", "Start"));
        app.ensure_layout(40);

        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.loading());
        assert_eq!(
            app.take_pending_play(),
            Some(PendingPlay {
                url: Url::parse("https://example.com/img.png").unwrap(),
                kind: MediaKind::Image,
            })
        );
        assert!(app.link_number_buf.is_empty());

        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.loading());
        assert_eq!(app.address_bar(), "https://example.com/1");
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
            reader_blocks: None,
            forms: Vec::new(),
        snapshot_id: None,
        };

        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut().push_history_page(page);
        let layout = app.ensure_layout(40).unwrap();
        let line1 = layout.targets[1].line;
        let line2 = layout.targets[2].line;
        let line3 = layout.targets[3].line;
        assert!(line1 > 0 && line2 > line1 && line3 > line2);

        app.tab_mut().scroll = line1;
        app.viewport_height = line2 - line1 + 1;
        app.tab_mut().selected_target = None;

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target(), Some(1));

        app.tab_mut().selected_target = None;
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.selected_target(), Some(2));

        app.tab_mut().selected_target = None;
        app.tab_mut().scroll = line3 + 1;
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_target(), Some(0));
    }

    #[test]
    fn routes_youtube_videos_to_play_and_other_youtube_urls_to_load() {
        let mut app = App::new(Arc::new(DummyEngine));

        let video_url = Url::parse("https://youtu.be/dQw4w9WgXcQ").unwrap();
        app.open_url(video_url.clone());
        assert!(!app.loading());
        assert_eq!(
            app.take_pending_play(),
            Some(PendingPlay {
                url: video_url,
                kind: MediaKind::Video,
            })
        );

        let channel_url = Url::parse("https://www.youtube.com/@rustlang").unwrap();
        app.open_url(channel_url);
        assert!(app.loading());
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
    fn toggle_js_mode_reloads_in_place_without_duplicating_or_wiping_history() {
        struct TaggedEngine(&'static str);
        impl Engine for TaggedEngine {
            fn load(&self, url: &Url) -> Result<Page, EngineError> {
                Ok(Page {
                    url: url.clone(),
                    title: self.0.to_string(),
                    blocks: vec![Block::Preformatted(self.0.to_string())],
                    reader_blocks: None,
                    forms: Vec::new(),
        snapshot_id: None,
                })
            }
        }

        let mut app = App::with_engines(
            Arc::new(TaggedEngine("static")),
            Arc::new(TaggedEngine("firefox")),
            false,
            None,
        );
        assert!(!app.js_mode());

        // Toggle with no page loaded yet: updates mode & status without starting a load.
        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.js_mode());
        assert!(!app.loading());
        assert!(app.status_message.contains("Firefox"));

        // Toggle back to static, push A and B, go back to A, then toggle JS on A.
        app.handle_key(key(KeyCode::Char('J')));
        assert!(!app.js_mode());
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/a", "A"));
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/b", "B"));
        app.go_back();
        assert_eq!(app.current_page().unwrap().title, "A");

        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.js_mode());
        assert!(app.loading());

        let msg = app
            .rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        app.tx.send(msg).unwrap();
        app.poll_loads();

        assert!(!app.loading());
        assert_eq!(app.current_page().unwrap().title, "firefox");
        // History length stayed 2 and forward entry B is still preserved.
        assert_eq!(app.tab().history.len(), 2);
        app.go_forward();
        assert_eq!(app.current_page().unwrap().title, "B");
    }

    #[test]
    fn tabs_have_independent_state_and_route_async_responses_to_origin_tab() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut()
            .push_history_page(sample_page("https://tab1.example/", "Tab1"));
        app.tab_mut().scroll = 5;
        let tab1_id = app.tab().id;

        // Cannot close the last remaining tab.
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.tab_count(), 1);

        // Start a load in tab 1, then open tab 2 and switch to it.
        app.tab_mut().active_request_id = Some(10);
        app.tab_mut().loading = true;

        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.active_tab, 1);
        assert!(app.current_page().is_none());

        // Toggle JS mode only in tab 2.
        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.js_mode());

        // Response for tab 1 arrives while tab 2 is active.
        app.tx
            .send(LoadResult {
                tab_id: tab1_id,
                request_id: 10,
                replace_current: false,
                from_post: false,
                outcome: LoadOutcome::Page(sample_page("https://tab1.example/next", "Tab1Next")),
            })
            .unwrap();
        app.poll_loads();

        // Tab 2 is still empty and still in JS mode.
        assert!(app.current_page().is_none());
        assert!(app.js_mode());

        // Switch back to tab 1 with '[': it received Tab1Next and stayed in HTML mode.
        app.handle_key(key(KeyCode::Char('[')));
        assert_eq!(app.active_tab, 0);
        assert!(!app.js_mode());
        assert_eq!(app.current_page().unwrap().title, "Tab1Next");

        // Switch with ']' and close tab 2 with 'x'.
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.active_tab, 1);
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.tab_count(), 1);
        assert_eq!(app.active_tab, 0);
        assert_eq!(app.current_page().unwrap().title, "Tab1Next");
    }

    #[test]
    fn bookmarks_add_open_delete_and_surface_corruption() {
        let path = temp_bookmarks_file("flow");
        let dir = path.parent().unwrap().to_path_buf();
        let mut app = App::new(Arc::new(DummyEngine)).with_bookmarks_path(path.clone());

        app.tab_mut()
            .push_history_page(sample_page("https://rust-lang.org/", "Rust"));
        app.handle_key(key(KeyCode::Char('b')));
        assert!(app.status_message.contains("Bookmarked:"));

        // Duplicate is rejected cleanly.
        app.handle_key(key(KeyCode::Char('b')));
        assert!(app.status_message.contains("already bookmarked"));

        // Open bookmarks list as a normal Page with links.
        app.handle_key(key(KeyCode::Char('B')));
        assert_eq!(app.current_page().unwrap().url.as_str(), BOOKMARKS_PAGE_URL);
        app.ensure_layout(60);

        // Select bookmark #1 with Tab and delete it with 'd'.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.status_message.contains("Removed bookmark:"));
        assert!(storage::load_bookmarks(&path).unwrap().is_empty());

        // Corrupted file surfaces visible error and is NOT overwritten.
        fs::write(&path, b"corrupted!").unwrap();
        app.handle_key(key(KeyCode::Char('B')));
        assert!(app.status_message.contains("Corrupted bookmarks file"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "corrupted!");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_back_and_forward_restore_scroll_and_cap_size() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/a", "A"));
        app.tab_mut().scroll = 4;

        app.tab_mut()
            .push_history_page(sample_page("https://example.com/b", "B"));
        app.tab_mut().scroll = 2;

        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.current_page().unwrap().title, "A");
        assert_eq!(app.scroll(), 4);

        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.current_page().unwrap().title, "B");
        assert_eq!(app.scroll(), 2);

        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.current_page().unwrap().title, "A");
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/c", "C"));
        assert_eq!(app.tab().history.len(), 2);
        assert_eq!(app.current_page().unwrap().title, "C");

        for i in 0..60 {
            app.tab_mut().push_history_page(sample_page(
                &format!("https://example.com/{i}"),
                &format!("P{i}"),
            ));
        }
        assert_eq!(app.tab().history.len(), MAX_HISTORY);
    }

    #[test]
    fn layout_cache_reuses_same_page_and_width_and_invalidates_on_change() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/", "Cache"));

        let ptr1 = app.ensure_layout(40).unwrap() as *const PageLayout;
        let ptr2 = app.ensure_layout(40).unwrap() as *const PageLayout;
        assert_eq!(ptr1, ptr2);

        app.ensure_layout(20);
        assert_eq!(app.tab().cached_layout.as_ref().unwrap().width, 20);
    }

    #[test]
    fn form_fields_edit_toggle_select_and_refresh_layout() {
        use crate::engine::{Field, FormEnctype, SelectOption};

        let page = Page {
            url: Url::parse("https://example.com/form").unwrap(),
            title: "Form".to_string(),
            blocks: vec![
                Block::Field { form: 0, field: 0 },
                Block::Field { form: 0, field: 1 },
                Block::Field { form: 0, field: 2 },
                Block::Field { form: 0, field: 3 },
                Block::Field { form: 0, field: 4 },
                Block::Field { form: 0, field: 5 },
            ],
            reader_blocks: None,
            forms: vec![Form {
                method: FormMethod::Post,
                action: Url::parse("https://example.com/submit").unwrap(),
                enctype: FormEnctype::UrlEncoded,
                is_implicit: false,
                fields: vec![
                    Field {
                        name: "user".into(),
                        label: "Użytkownik".into(),
                        value: String::new(),
                        kind: FieldKind::Text,
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                    Field {
                        name: "pass".into(),
                        label: "Hasło".into(),
                        value: String::new(),
                        kind: FieldKind::Password,
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                    Field {
                        name: "remember".into(),
                        label: "Zapamiętaj".into(),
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
                        kind: FieldKind::Radio { checked: true },
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                    Field {
                        name: "plan".into(),
                        label: "Pro".into(),
                        value: "pro".into(),
                        kind: FieldKind::Radio { checked: false },
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                    Field {
                        name: "lang".into(),
                        label: "Język".into(),
                        value: "pl".into(),
                        kind: FieldKind::Select {
                            options: vec![
                                SelectOption {
                                    value: "pl".into(),
                                    label: "Polski".into(),
                                },
                                SelectOption {
                                    value: "en".into(),
                                    label: "English".into(),
                                },
                            ],
                        },
                        disabled: false,
                        dom_id: None,
                        password_len: None,
                    },
                ],
            }],
            snapshot_id: None,
        };

        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut().push_history_page(page);
        app.ensure_layout(60);

        // Edit text field #1 -> "ala"
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::EditingField);
        for c in "ala".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.current_page().unwrap().forms[0].fields[0].value, "ala");
        assert!(app.tab().cached_layout.is_none());
        app.ensure_layout(60);

        // Toggle checkbox #3
        app.handle_key(key(KeyCode::Char('3')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.current_page().unwrap().forms[0].fields[2].kind,
            FieldKind::Checkbox { checked: true }
        );
        assert!(app.tab().cached_layout.is_none());
        app.ensure_layout(60);

        // Select radio #5 -> unchecks #4
        app.handle_key(key(KeyCode::Char('5')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.current_page().unwrap().forms[0].fields[3].kind,
            FieldKind::Radio { checked: false }
        );
        assert_eq!(
            app.current_page().unwrap().forms[0].fields[4].kind,
            FieldKind::Radio { checked: true }
        );
        app.ensure_layout(60);

        // Cycle select #6 -> "en"
        app.handle_key(key(KeyCode::Char('6')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.current_page().unwrap().forms[0].fields[5].value, "en");
    }

    #[test]
    fn enter_in_sole_text_input_submits_form_and_clears_password_and_guards_post_history() {
        use crate::engine::{Field, FormEnctype, FormRequest};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RecordingEngine {
            loads: Arc<AtomicUsize>,
            submits: Arc<AtomicUsize>,
        }
        impl Engine for RecordingEngine {
            fn load(&self, url: &Url) -> Result<Page, EngineError> {
                self.loads.fetch_add(1, Ordering::SeqCst);
                Ok(sample_page(url.as_str(), "Loaded"))
            }
            fn submit(&self, req: &FormRequest) -> Result<Page, EngineError> {
                self.submits.fetch_add(1, Ordering::SeqCst);
                Ok(Page {
                    url: req.url.clone(),
                    title: "Po wysłaniu".to_string(),
                    blocks: vec![Block::Paragraph(vec![Span::Text("Zalogowano".into())])],
                    reader_blocks: None,
                    forms: Vec::new(),
        snapshot_id: None,
                })
            }
        }

        let loads = Arc::new(AtomicUsize::new(0));
        let submits = Arc::new(AtomicUsize::new(0));
        let engine = Arc::new(RecordingEngine {
            loads: Arc::clone(&loads),
            submits: Arc::clone(&submits),
        });

        let login_page = Page {
            url: Url::parse("https://example.com/login").unwrap(),
            title: "Login".to_string(),
            blocks: vec![Block::Field { form: 0, field: 0 }],
            reader_blocks: None,
            forms: vec![Form {
                method: FormMethod::Post,
                action: Url::parse("https://example.com/login").unwrap(),
                enctype: FormEnctype::UrlEncoded,
                is_implicit: false,
                fields: vec![Field {
                    name: "pw".into(),
                    label: "Hasło".into(),
                    value: String::new(),
                    kind: FieldKind::Password,
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                }],
            }],
            snapshot_id: None,
        };

        let mut app = App::new(engine);
        app.tab_mut().push_history_page(login_page);
        app.ensure_layout(60);

        // Enter on sole password field -> edit -> type secret -> Enter submits automatically.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        for c in "SuP3rS3cr3t".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));

        assert!(app.loading());
        assert!(!app.status_message.contains("SuP3rS3cr3t"));
        assert!(!app.address_bar().contains("SuP3rS3cr3t"));
        // Password must be cleared from the stored login page in history immediately.
        assert!(app.current_page().unwrap().forms[0].fields[0].value.is_empty());

        let msg = app
            .rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        app.tx.send(msg).unwrap();
        app.poll_loads();
        assert_eq!(submits.load(Ordering::SeqCst), 1);
        assert_eq!(app.current_page().unwrap().title, "Po wysłaniu");

        // Back / forward / J on a POST result must NOT re-submit or re-load.
        app.go_back();
        assert_eq!(app.current_page().unwrap().title, "Login");
        app.go_forward();
        assert_eq!(app.current_page().unwrap().title, "Po wysłaniu");
        assert!(app.status_message.contains("POST"));

        app.handle_key(key(KeyCode::Char('J')));
        assert!(!app.loading());
        assert_eq!(submits.load(Ordering::SeqCst), 1);
        assert_eq!(loads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn question_mark_opens_help_page() {
        let mut app = App::new(Arc::new(DummyEngine));
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.current_page().unwrap().url.as_str(), HELP_PAGE_URL);
        assert_eq!(app.current_page().unwrap().title, "Help");
        let help_text = format!("{:?}", app.current_page().unwrap().blocks);
        assert!(help_text.contains("f / Ctrl+F"));
        assert!(help_text.contains("reader mode"));
        assert!(help_text.contains("mouse capture"));
        assert!(help_text.contains("Open settings page"));

        app.set_language(Language::Pl);
        assert_eq!(app.current_page().unwrap().title, "Pomoc");
        let help_pl = format!("{:?}", app.current_page().unwrap().blocks);
        assert!(help_pl.contains("Otwórz stronę ustawień"));
    }

    #[test]
    fn in_page_search_cycles_matches_with_n_and_shift_n_and_clears_on_esc() {
        let page = Page {
            url: Url::parse("https://example.com/text").unwrap(),
            title: "Tekst".to_string(),
            blocks: vec![
                Block::Paragraph(vec![Span::Text("Zażółć pierwszy".to_string())]),
                Block::Preformatted("1\n2\n3\n4\n5".to_string()),
                Block::Paragraph(vec![Span::Text("ZAŻÓŁĆ drugi".to_string())]),
            ],
            reader_blocks: None,
            forms: Vec::new(),
        snapshot_id: None,
        };

        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut().push_history_page(page);
        app.viewport_height = 3;
        app.ensure_layout(40);

        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.mode, Mode::Searching);
        for c in "zażółć".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.search_matches().len(), 2);
        assert_eq!(app.active_search_match(), Some(0));
        assert_eq!(app.scroll(), 0);

        // Next match scrolls down to second occurrence.
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.active_search_match(), Some(1));
        assert!(app.scroll() > 0);

        // Wraps back to first match.
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.active_search_match(), Some(0));

        // Previous match wraps to last match.
        app.handle_key(key(KeyCode::Char('N')));
        assert_eq!(app.active_search_match(), Some(1));

        // Esc clears search highlights and state.
        app.handle_key(key(KeyCode::Esc));
        assert!(app.search_matches().is_empty());
        assert_eq!(app.active_search_match(), None);
        assert!(app.status_message.contains("Search ended"));
    }

    #[test]
    fn reader_mode_toggles_content_and_keeps_forms_working_and_falls_back() {
        use crate::engine::static_html::parse_html;

        let html = r#"
        <html><body>
          <nav><a href="/menu">Menu</a></nav>
          <main>
            <p>Główny artykuł</p>
            <form method="POST" action="/save">
              <input type="text" name="note" value="start">
              <button type="submit">Zapisz</button>
            </form>
          </main>
        </body></html>
        "#;
        let page = parse_html(html, &Url::parse("https://example.com/art").unwrap());

        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut().push_history_page(page);
        app.ensure_layout(60);
        // Full mode has 3 targets: Menu link, text input, submit button.
        assert_eq!(app.current_layout().unwrap().targets.len(), 3);

        // Toggle reader mode: Menu link disappears, form input + submit remain.
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.reader_mode());
        assert!(app.status_message.contains("enabled"));
        app.ensure_layout(60);
        assert_eq!(app.current_layout().unwrap().targets.len(), 2);

        // Edit text field in reader mode (target #1).
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::EditingField);
        app.handle_key(key(KeyCode::Char('!')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.current_page().unwrap().forms[0].fields[0].value,
            "start!"
        );

        // Toggle reader mode off: edited value is preserved in full mode too.
        app.handle_key(key(KeyCode::Char('r')));
        assert!(!app.reader_mode());
        assert_eq!(
            app.current_page().unwrap().forms[0].fields[0].value,
            "start!"
        );

        // Fallback on page without reader_blocks shows message and full content.
        app.tab_mut()
            .push_history_page(sample_page("https://example.com/no-reader", "Brak"));
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.reader_mode());
        assert!(app.status_message.contains("showing full page"));
        assert!(!app.ensure_layout(60).unwrap().lines.is_empty());
    }

    #[test]
    fn mouse_scrolls_clicks_links_fields_tabs_and_toggles_capture() {
        use crate::engine::static_html::parse_html;

        let html = r#"
        <html><body>
          <p><a href="https://example.com/target">Kliknij</a></p>
          <form method="GET" action="/go">
            <input type="checkbox" name="ok">
          </form>
          <pre>1
2
3
4
5
6
7
8</pre>
        </body></html>
        "#;
        let page = parse_html(html, &Url::parse("https://example.com/").unwrap());

        let mut app = App::new(Arc::new(DummyEngine));
        app.tab_mut().push_history_page(page);
        app.viewport_height = 4;
        app.ensure_layout(60);
        let total = app.current_layout().unwrap().lines.len();
        app.set_layout_metrics(total, 0);
        app.hit_map = UiHitMap {
            tab_bar_y: Some(0),
            tab_ranges: vec![(0, 10, 0), (11, 21, 1)],
            content_x: 1,
            content_y: 4,
            content_width: 60,
            content_height: 4,
        };

        let make_mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // Wheel scrolls down and up.
        app.handle_mouse(make_mouse(MouseEventKind::ScrollDown, 5, 5));
        assert_eq!(app.scroll(), MOUSE_SCROLL_LINES);
        app.handle_mouse(make_mouse(MouseEventKind::ScrollUp, 5, 5));
        assert_eq!(app.scroll(), 0);

        // Click checkbox field (line 2 -> content_y + 2 = 6).
        let field_line = app.current_layout().unwrap().targets[1].line as u16;
        app.handle_mouse(make_mouse(
            MouseEventKind::Down(MouseButton::Left),
            2,
            4 + field_line,
        ));
        assert_eq!(
            app.current_page().unwrap().forms[0].fields[0].kind,
            FieldKind::Checkbox { checked: true }
        );
        app.ensure_layout(60);

        // Click link (line 0 -> content_y = 4) starts loading target URL.
        app.handle_mouse(make_mouse(MouseEventKind::Down(MouseButton::Left), 2, 4));
        assert!(app.loading());
        assert_eq!(app.address_bar(), "https://example.com/target");

        // Create second tab, then click tab 1 in tab bar to switch back.
        app.new_tab();
        assert_eq!(app.active_tab, 1);
        app.hit_map.tab_bar_y = Some(0);
        app.hit_map.tab_ranges = vec![(0, 10, 0), (11, 21, 1)];
        app.handle_mouse(make_mouse(MouseEventKind::Down(MouseButton::Left), 3, 0));
        assert_eq!(app.active_tab, 0);

        // Toggle mouse capture off with 'm': mouse events are ignored.
        app.handle_key(key(KeyCode::Char('m')));
        assert!(!app.mouse_capture);
        app.handle_mouse(make_mouse(MouseEventKind::ScrollDown, 5, 5));
        assert_eq!(app.scroll(), 0);

        // Toggle mouse capture back on with 'm'.
        app.handle_key(key(KeyCode::Char('m')));
        assert!(app.mouse_capture);
    }

    #[test]
    fn persistent_history_records_filters_opens_clears_and_protects_corrupted_file() {
        let tmp = tempfile::tempdir().unwrap();
        let history_path = tmp.path().join("history");
        let mut app = App::new(Arc::new(DummyEngine)).with_history_path(history_path.clone());
        let tab_id = app.tab().id;

        // 1. Normal GET load with userinfo -> saved without userinfo.
        app.tab_mut().active_request_id = Some(1);
        app.tab_mut().loading = true;
        app.tx
            .send(LoadResult {
                tab_id,
                request_id: 1,
                replace_current: false,
                from_post: false,
                outcome: LoadOutcome::Page(sample_page(
                    "https://user:pass@example.com/secret",
                    "Sekret",
                )),
            })
            .unwrap();
        app.poll_loads();

        // 2. POST result -> must NOT be saved to persistent history.
        app.tab_mut().active_request_id = Some(2);
        app.tab_mut().loading = true;
        app.tx
            .send(LoadResult {
                tab_id,
                request_id: 2,
                replace_current: false,
                from_post: true,
                outcome: LoadOutcome::Page(sample_page("https://example.com/post-result", "Post")),
            })
            .unwrap();
        app.poll_loads();

        // 3. Internal help page -> must NOT be saved to persistent history.
        app.handle_key(key(KeyCode::Char('?')));

        let saved = storage::load_history(&history_path).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].url.as_str(), "https://example.com/secret");

        // Open history page with 'H'.
        app.handle_key(key(KeyCode::Char('H')));
        assert_eq!(app.current_page().unwrap().url.as_str(), HISTORY_PAGE_URL);

        // Press 'c' -> asks for confirmation; 'n' cancels.
        app.handle_key(key(KeyCode::Char('c')));
        assert_eq!(app.mode, Mode::Confirming);
        assert!(app.status_message.contains("[y/n]"));
        // In English mode, 't' does not confirm.
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(app.mode, Mode::Confirming);
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(storage::load_history(&history_path).unwrap().len(), 1);

        // Press 'c' then 'y' -> clears history on disk and refreshes page.
        app.handle_key(key(KeyCode::Char('c')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, Mode::Normal);
        assert!(storage::load_history(&history_path).unwrap().is_empty());

        // Corrupted file at startup -> visible error and NOT overwritten on new visits.
        fs::write(&history_path, b"corrupt-json").unwrap();
        let mut app2 = App::new(Arc::new(DummyEngine)).with_history_path(history_path.clone());
        assert!(app2.status_message.contains("Corrupted history file"));
        let tab2_id = app2.tab().id;
        app2.tab_mut().active_request_id = Some(1);
        app2.tx
            .send(LoadResult {
                tab_id: tab2_id,
                request_id: 1,
                replace_current: false,
                from_post: false,
                outcome: LoadOutcome::Page(sample_page("https://example.com/new", "New")),
            })
            .unwrap();
        app2.poll_loads();
        assert_eq!(fs::read_to_string(&history_path).unwrap(), "corrupt-json");
    }

    #[test]
    fn address_bar_suggests_from_bookmarks_and_history_and_tab_completes() {
        let tmp = tempfile::tempdir().unwrap();
        let bm_path = tmp.path().join("bookmarks");
        let hist_path = tmp.path().join("history");

        storage::save_bookmarks(
            &bm_path,
            &[Bookmark {
                title: "Rust Lang".into(),
                url: Url::parse("https://www.rust-lang.org/").unwrap(),
            }],
        )
        .unwrap();
        storage::save_history(
            &hist_path,
            &[
                HistoryRecord {
                    title: "Rust Docs".into(),
                    url: Url::parse("https://docs.rs/").unwrap(),
                },
                HistoryRecord {
                    title: "Rust Duplicate".into(),
                    url: Url::parse("https://www.rust-lang.org/").unwrap(),
                },
            ],
        )
        .unwrap();

        let mut app = App::new(Arc::new(DummyEngine))
            .with_bookmarks_path(bm_path)
            .with_history_path(hist_path);

        app.handle_key(key(KeyCode::Char('g')));
        for c in "rust".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        // Deduplicated: rust-lang.org (bookmark, prefix match) + docs.rs (title match).
        assert_eq!(app.address_suggestions.len(), 2);
        assert_eq!(app.address_suggestions[0].url, "https://www.rust-lang.org/");
        assert!(app.address_suggestions[0].is_bookmark);
        assert_eq!(app.address_suggestions[1].url, "https://docs.rs/");

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.address_input, "https://www.rust-lang.org/");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.address_input, "https://docs.rs/");
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.address_input, "https://www.rust-lang.org/");
    }

    #[test]
    fn download_prompt_selected_link_and_cancel_cleanup() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            // 1. Probe for 'D' on selected link
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"doc.pdf\"\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPDF!",
                );
            }
            // 2. Actual download after 't'
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPDF!",
                );
            }
            // 3. Slow streaming download that will be cancelled with 'X'
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\n",
                );
                for _ in 0..50 {
                    if s.write_all(&[b'A'; 1024]).is_err() {
                        break;
                    }
                    let _ = s.flush();
                    thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let client = Arc::new(HttpClient::new().unwrap());
        let mut app = App::new(Arc::new(DummyEngine));
        app.set_downloader(client, Some(tmp.path().to_path_buf()));

        let dl_url = Url::parse(&format!("http://{addr}/files/doc.pdf")).unwrap();
        app.tab_mut().push_history_page(Page {
            url: Url::parse(&format!("http://{addr}/")).unwrap(),
            title: "Index".into(),
            blocks: vec![Block::Paragraph(vec![Span::Link {
                text: "Pobierz PDF".into(),
                url: dl_url.clone(),
            }])],
            reader_blocks: None,
            forms: Vec::new(),
        snapshot_id: None,
        });
        app.ensure_layout(60);

        // Select link #1 and press 'D' -> probes and asks t/n.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('D')));
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.mode != Mode::Confirming && Instant::now() < deadline {
            app.poll_loads();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.mode, Mode::Confirming);
        assert!(app.status_message.contains("doc.pdf"));
        assert!(app.status_message.contains("4 B"));

        // Confirm with 'y' (English default) -> downloads to temp dir.
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, Mode::Normal);
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.active_download.is_some() && Instant::now() < deadline {
            app.poll_loads();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(app.active_download.is_none());
        assert!(app.status_message.contains("Downloaded:"));
        assert_eq!(fs::read(tmp.path().join("doc.pdf")).unwrap(), b"PDF!");

        // Trigger slow download via LoadOutcome::Download, confirm 'y', then cancel with 'X'.
        let slow_offer = DownloadOffer {
            url: Url::parse(&format!("http://{addr}/slow.bin")).unwrap(),
            filename: "slow.bin".into(),
            content_length: Some(1_000_000),
            content_type: "application/octet-stream".into(),
        };
        app.prompt_download(slow_offer);
        assert_eq!(app.mode, Mode::Confirming);
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.active_download.is_some());

        thread::sleep(Duration::from_millis(40));
        app.handle_key(key(KeyCode::Char('X')));
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.active_download.is_some() && Instant::now() < deadline {
            app.poll_loads();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(app.active_download.is_none());
        assert!(app.status_message.contains("Download cancelled"));
        assert!(!tmp.path().join("slow.bin").exists());

        let _ = server.join();
    }

    #[test]
    fn inline_images_lazy_load_near_viewport_render_partial_scroll_and_toggle() {
        use image::{ImageBuffer, ImageFormat, Rgba};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui_image::picker::ProtocolType;
        use std::io::{Cursor, Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;
        use std::time::{Duration, Instant};

        let mut png_buf = Cursor::new(Vec::new());
        let img: image::DynamicImage =
            ImageBuffer::from_pixel(40, 80, Rgba([10u8, 180, 220, 255])).into();
        img.write_to(&mut png_buf, ImageFormat::Png).unwrap();
        let png = png_buf.into_inner();

        let near_hits = Arc::new(AtomicUsize::new(0));
        let far_hits = Arc::new(AtomicUsize::new(0));
        let near_hits_srv = Arc::clone(&near_hits);
        let far_hits_srv = Arc::clone(&far_hits);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let server = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                if let Ok((mut s, _)) = listener.accept() {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("/near.png") {
                        near_hits_srv.fetch_add(1, Ordering::Relaxed);
                    } else if req.contains("/far.png") {
                        far_hits_srv.fetch_add(1, Ordering::Relaxed);
                    }
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png.len()
                    );
                    let _ = s.write_all(header.as_bytes());
                    let _ = s.write_all(&png);
                } else {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let near_url = Url::parse(&format!("http://{addr}/near.png")).unwrap();
        let far_url = Url::parse(&format!("http://{addr}/far.png")).unwrap();

        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Kitty);
        let client = Arc::new(HttpClient::new().unwrap());

        let mut app = App::new(Arc::new(DummyEngine));
        app.set_downloader(client, None);
        app.set_image_picker(Some(picker), false);

        let mut blocks = vec![Block::Image {
            alt: "Bliski".into(),
            url: near_url.clone(),
        }];
        for idx in 0..80 {
            blocks.push(Block::Paragraph(vec![Span::Text(format!("Linia {idx}"))]));
        }
        blocks.push(Block::Image {
            alt: "Daleki".into(),
            url: far_url,
        });

        app.tab_mut().push_history_page(Page {
            url: Url::parse("https://example.com/gallery").unwrap(),
            title: "Galeria".into(),
            blocks,
            reader_blocks: None,
            forms: Vec::new(),
        snapshot_id: None,
        });

        let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while app.image_manager.cell_size_for(&near_url, 58).is_none() && Instant::now() < deadline
        {
            app.poll_loads();
            thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(near_hits.load(Ordering::Relaxed), 1);
        assert_eq!(
            far_hits.load(Ordering::Relaxed),
            0,
            "far off-screen image must not be fetched yet"
        );

        // Render with image ready -> Kitty Unicode placeholder appears in buffer.
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let has_placeholder = |term: &Terminal<TestBackend>| {
            term.backend()
                .buffer()
                .content()
                .iter()
                .any(|c| c.symbol().contains('\u{10EEEE}'))
        };
        assert!(has_placeholder(&terminal));

        // Partial scroll: scroll down 2 lines so top of image is clipped.
        app.tab_mut().scroll = 2;
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(has_placeholder(&terminal));

        // Toggle images off with 'i' -> clears placeholders and requests graphics clear.
        app.handle_key(key(KeyCode::Char('i')));
        assert!(!app.images_enabled());
        assert!(app.take_needs_graphics_clear());
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(!has_placeholder(&terminal));

        // Toggle back on and scroll to bottom -> far image is now fetched.
        app.handle_key(key(KeyCode::Char('i')));
        assert!(app.images_enabled());
        app.tab_mut().scroll = 150;
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while far_hits.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            app.poll_loads();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(far_hits.load(Ordering::Relaxed), 1);

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
    }

    #[test]
    fn js_mode_interacts_masks_passwords_blocks_http_password_submit_handles_stale_and_closes_tabs()
    {
        use crate::engine::{Field, FormEnctype, JsAction, JsInteractionOutcome};
        use std::sync::Mutex;

        struct MockJsEngine {
            actions: Mutex<Vec<(u64, u64, JsAction)>>,
            closed_tabs: Mutex<Vec<u64>>,
            next_outcome: Mutex<Option<JsInteractionOutcome>>,
        }

        impl Engine for MockJsEngine {
            fn load(&self, url: &Url) -> Result<Page, EngineError> {
                Ok(sample_page(url.as_str(), "JS"))
            }

            fn interact(
                &self,
                tab_id: u64,
                snapshot_id: u64,
                action: &JsAction,
            ) -> Result<JsInteractionOutcome, EngineError> {
                self.actions
                    .lock()
                    .unwrap()
                    .push((tab_id, snapshot_id, action.clone()));
                Ok(self
                    .next_outcome
                    .lock()
                    .unwrap()
                    .take()
                    .expect("mock outcome configured"))
            }

            fn close_tab(&self, tab_id: u64) {
                self.closed_tabs.lock().unwrap().push(tab_id);
            }
        }

        let js_engine = Arc::new(MockJsEngine {
            actions: Mutex::new(Vec::new()),
            closed_tabs: Mutex::new(Vec::new()),
            next_outcome: Mutex::new(None),
        });

        let mut app = App::with_engines(
            Arc::new(DummyEngine),
            Arc::clone(&js_engine) as Arc<dyn Engine>,
            true,
            None,
        );

        let http_page = Page {
            url: Url::parse("http://127.0.0.1:8080/login").unwrap(),
            title: "JS Login".to_string(),
            blocks: vec![
                Block::Field { form: 0, field: 0 },
                Block::Field { form: 0, field: 1 },
                Block::Paragraph(vec![Span::Clickable {
                    text: "Bez href".to_string(),
                    dom_id: "9".to_string(),
                }]),
            ],
            reader_blocks: None,
            forms: vec![Form {
                method: FormMethod::Post,
                action: Url::parse("http://127.0.0.1:8080/login").unwrap(),
                enctype: FormEnctype::UrlEncoded,
                is_implicit: false,
                fields: vec![
                    Field {
                        name: "pw".into(),
                        label: "Hasło".into(),
                        value: String::new(),
                        kind: FieldKind::Password,
                        disabled: false,
                        dom_id: Some("1".into()),
                        password_len: Some(0),
                    },
                    Field {
                        name: "go".into(),
                        label: "Wyślij".into(),
                        value: "1".into(),
                        kind: FieldKind::Submit,
                        disabled: false,
                        dom_id: Some("2".into()),
                        password_len: None,
                    },
                ],
            }],
            snapshot_id: Some(7),
        };

        app.tab_mut().push_history_page(http_page);
        app.ensure_layout(60);

        // 1. Submitting password form over HTTP must be blocked in JS mode.
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.status_message.contains("HTTP"));
        assert!(js_engine.actions.lock().unwrap().is_empty());

        // 2. Clicking clickable element without href sends JsAction::Click and handles Stale refresh.
        let refreshed_page = Page {
            url: Url::parse("http://127.0.0.1:8080/login").unwrap(),
            title: "Odświeżona".to_string(),
            blocks: vec![Block::Paragraph(vec![Span::Text("Nowy stan".to_string())])],
            reader_blocks: None,
            forms: Vec::new(),
            snapshot_id: Some(8),
        };
        *js_engine.next_outcome.lock().unwrap() = Some(JsInteractionOutcome::Stale {
            page: refreshed_page,
            reason: "element zmienił swoją treść lub funkcję".to_string(),
        });

        app.handle_key(key(KeyCode::Char('3')));
        app.handle_key(key(KeyCode::Enter));
        let msg = app
            .rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        app.tx.send(msg).unwrap();
        app.poll_loads();

        assert!(app.status_message.contains("Page changed"));
        assert!(app.status_message.contains("view refreshed"));
        assert_eq!(app.current_page().unwrap().snapshot_id, Some(8));

        // 3. Opening and closing a second tab closes its JS context.
        app.new_tab();
        let second_tab_id = app.tab().id;
        app.close_tab();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while js_engine.closed_tabs.lock().unwrap().is_empty()
            && std::time::Instant::now() < deadline
        {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(*js_engine.closed_tabs.lock().unwrap(), vec![second_tab_id]);
    }

    #[test]
    fn settings_page_switches_language_live_validates_search_persists_and_respects_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");

        let term_env = TermEnv {
            term: Some("xterm-256color".to_owned()),
            term_program: None,
            colorterm: None,
            kitty_window_id: false,
            ssh: false,
            display: false,
            wayland: false,
        };
        let mut app = App::new(Arc::new(DummyEngine));
        app.configure_settings(
            Settings::default(),
            Some(cfg_path.clone()),
            None,
            CliOverrides {
                video_mode: Some(VideoMode::Sixel),
                image_mode: None,
                js_mode: false,
            },
            term_env.clone(),
        );

        // Open settings page with 'S'.
        app.handle_key(key(KeyCode::Char('S')));
        assert_eq!(app.current_page().unwrap().url.as_str(), SETTINGS_PAGE_URL);
        assert_eq!(app.current_page().unwrap().title, "Settings");
        app.ensure_layout(80);

        // Target #1 is Language -> switch EN -> PL live without restart.
        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.language(), Language::Pl);
        assert_eq!(app.current_page().unwrap().title, "Ustawienia");
        assert_eq!(settings::load_settings(&cfg_path).unwrap().language, Language::Pl);

        // Polish confirmation uses t/n, not y/n.
        app.prompt_download(DownloadOffer {
            url: Url::parse("https://example.com/a.bin").unwrap(),
            filename: "a.bin".into(),
            content_length: Some(10),
            content_type: "application/octet-stream".into(),
        });
        assert_eq!(app.mode, Mode::Confirming);
        assert!(app.status_message.contains("[t/n]"));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, Mode::Confirming);
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.mode, Mode::Normal);

        // Target #2 is Search engine -> invalid template rejected, valid template saved.
        app.ensure_layout(80);
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::EditingField);
        app.handle_key(key(KeyCode::Delete));
        for ch in "javascript:alert({})".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.status_message.contains("Błąd:"));
        assert_eq!(
            app.settings().search_template,
            net::DEFAULT_SEARCH_TEMPLATE
        );

        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Delete));
        for ch in "https://search.example/?q={}".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.settings().search_template,
            "https://search.example/?q={}"
        );

        // Target #4 is Mouse capture -> toggles immediately.
        app.ensure_layout(80);
        assert!(app.mouse_capture);
        app.handle_key(key(KeyCode::Char('4')));
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.mouse_capture);
        assert!(!settings::load_settings(&cfg_path).unwrap().mouse_capture);

        // Target #5 is Default JS mode -> applies to new tabs.
        app.ensure_layout(80);
        app.handle_key(key(KeyCode::Char('5')));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.settings().default_js_mode);

        // Target #6 is Video mode -> saved as drm, but CLI override (--video sixel) still wins.
        app.ensure_layout(80);
        app.handle_key(key(KeyCode::Char('6')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.settings().video_mode, Some(VideoMode::Drm));
        assert_eq!(app.effective_video_mode(), VideoMode::Sixel);

        // Corrupted config file -> visible error and never overwritten.
        fs::write(&cfg_path, b"corrupt{").unwrap();
        let err = settings::load_settings(&cfg_path).unwrap_err();
        let mut app2 = App::new(Arc::new(DummyEngine));
        app2.configure_settings(
            Settings::default(),
            None,
            Some(err),
            CliOverrides::default(),
            term_env,
        );
        assert!(app2.status_message.contains("Corrupted settings file"));
        app2.handle_key(key(KeyCode::Char('S')));
        app2.ensure_layout(80);
        app2.handle_key(key(KeyCode::Char('1')));
        app2.handle_key(key(KeyCode::Enter));
        assert_eq!(app2.language(), Language::En);
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), "corrupt{");
    }

    #[test]
    fn delete_and_ctrl_u_clear_field_editing_and_search_and_appear_in_help() {
        use crate::engine::{Field, FieldKind, Form, FormEnctype, FormMethod};

        let mut app = App::new(Arc::new(DummyEngine));
        let page = Page {
            url: Url::parse("https://example.com/").unwrap(),
            title: "Test".to_string(),
            blocks: vec![
                Block::Paragraph(vec![Span::Text("Przykładowy tekst".to_string())]),
                Block::Field { form: 0, field: 0 },
            ],
            reader_blocks: None,
            forms: vec![Form {
                method: FormMethod::Get,
                action: Url::parse("https://example.com/s").unwrap(),
                enctype: FormEnctype::UrlEncoded,
                is_implicit: false,
                fields: vec![Field {
                    name: "q".into(),
                    label: "Szukaj".into(),
                    value: "stara wartość".into(),
                    kind: FieldKind::Text,
                    disabled: false,
                    dom_id: None,
                    password_len: None,
                }],
            }],
            snapshot_id: None,
        };
        app.tab_mut().push_history_page(page);
        app.ensure_layout(60);

        // Open form field for editing and clear with Delete.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::EditingField);
        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Delete));
        let edit = app.field_edit.as_ref().unwrap();
        assert!(edit.value.is_empty());
        assert_eq!(edit.cursor, 0);

        // Type again and clear with Ctrl+U.
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(ctrl_key('u'));
        let edit = app.field_edit.as_ref().unwrap();
        assert!(edit.value.is_empty());
        assert_eq!(edit.cursor, 0);
        app.handle_key(key(KeyCode::Esc));

        // Open in-page search and clear with Delete, then Ctrl+U.
        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.mode, Mode::Searching);
        for c in "tekst".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Delete));
        assert!(app.search_input.is_empty());
        assert_eq!(app.search_cursor, 0);

        app.handle_key(key(KeyCode::Char('a')));
        app.handle_key(ctrl_key('u'));
        assert!(app.search_input.is_empty());
        assert_eq!(app.search_cursor, 0);
        app.handle_key(key(KeyCode::Esc));

        // Help page documents Delete / Ctrl+U.
        app.handle_key(key(KeyCode::Char('?')));
        let help_text = format!("{:?}", app.current_page().unwrap().blocks);
        assert!(help_text.contains("Delete / Ctrl+U"));
    }
}
