use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{self, Cursor, IsTerminal, Write};
use std::str::FromStr;
use std::sync::{Arc, mpsc};
use std::thread;

use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use ratatui::layout::Size;
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::sliced::SlicedProtocol;
use ratatui_image::{FilterType, FontSize, Resize};
use url::Url;

use crate::i18n::Language;
use crate::media::TermEnv;
use crate::net::HttpClient;
use crate::sanitize::sanitize_inline;

pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024; // 5 MiB compressed
pub const MAX_IMAGE_DIMENSION: u32 = 4096;
pub const MAX_DECODER_ALLOC_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB decoder cap
pub const MAX_CACHED_IMAGES: usize = 32;
pub const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024; // 32 MiB total cache cap
pub const MAX_IMAGE_HEIGHT_ROWS: u16 = 20;
pub const VIEWPORT_MARGIN_LINES: usize = 20;

const MAX_STORED_PIXEL_DIM: u32 = 1280;
const MAX_CONCURRENT_WORKERS: usize = 4;
const STDIO_QUERY_TIMEOUT_MS: i32 = 500;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImageMode {
    #[default]
    Auto,
    On,
    Off,
    Kitty,
    Iterm2,
    Sixel,
}

impl ImageMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ImageMode::Auto => "auto",
            ImageMode::On => "on",
            ImageMode::Off => "off",
            ImageMode::Kitty => "kitty",
            ImageMode::Iterm2 => "iterm2",
            ImageMode::Sixel => "sixel",
        }
    }

    pub fn all() -> &'static [ImageMode] {
        &[
            ImageMode::Auto,
            ImageMode::On,
            ImageMode::Off,
            ImageMode::Kitty,
            ImageMode::Iterm2,
            ImageMode::Sixel,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidImageMode(pub String);

impl InvalidImageMode {
    pub fn localized(&self, lang: Language) -> String {
        let val = sanitize_inline(&self.0);
        match lang {
            Language::En => format!(
                "Unknown image mode: {val} (allowed: auto, on, off, kitty, iterm2, sixel)"
            ),
            Language::Pl => format!(
                "Nieznany tryb obrazków: {val} (dozwolone: auto, on, off, kitty, iterm2, sixel)"
            ),
        }
    }
}

impl fmt::Display for InvalidImageMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.localized(Language::En))
    }
}

impl std::error::Error for InvalidImageMode {}

impl FromStr for ImageMode {
    type Err = InvalidImageMode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(ImageMode::Auto),
            "on" => Ok(ImageMode::On),
            "off" => Ok(ImageMode::Off),
            "kitty" => Ok(ImageMode::Kitty),
            "iterm2" => Ok(ImageMode::Iterm2),
            "sixel" => Ok(ImageMode::Sixel),
            other => Err(InvalidImageMode(other.to_owned())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageToggleError {
    DisabledByFlag,
    NotSupported,
}

#[derive(Debug)]
pub enum ImageDecodeError {
    UnsupportedFormat(String),
    TooLarge(String),
    Decode(String),
}

impl fmt::Display for ImageDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageDecodeError::UnsupportedFormat(fmt_name) => {
                write!(f, "Nieobsługiwany format obrazu: {}", sanitize_inline(fmt_name))
            }
            ImageDecodeError::TooLarge(detail) => {
                write!(f, "Obraz przekracza limity dekodera: {}", sanitize_inline(detail))
            }
            ImageDecodeError::Decode(detail) => {
                write!(f, "Błąd dekodowania obrazu: {}", sanitize_inline(detail))
            }
        }
    }
}

impl std::error::Error for ImageDecodeError {}

/// Detects or forces a terminal graphics [`Picker`] before entering raw mode / alternate screen.
///
/// Returns `None` when inline graphics are disabled (`ImageMode::Off`) or when `ImageMode::Auto`
/// finds no real graphics protocol (Linux TTY, Terminal.app, plain SSH, unsupported multiplexer).
pub fn detect_picker(mode: ImageMode, term_env: &TermEnv) -> Option<Picker> {
    if mode == ImageMode::Off {
        return None;
    }

    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();

    if mode == ImageMode::Auto {
        if !is_tty || matches!(term_env.term.as_deref(), Some("linux" | "dumb")) {
            return None;
        }
        let picker = query_terminal_picker()?;
        return (picker.protocol_type() != ProtocolType::Halfblocks).then_some(picker);
    }

    let mut picker = if is_tty {
        query_terminal_picker().unwrap_or_else(Picker::halfblocks)
    } else {
        Picker::halfblocks()
    };

    let forced_protocol = match mode {
        ImageMode::On => {
            if picker.protocol_type() != ProtocolType::Halfblocks {
                picker.protocol_type()
            } else {
                ProtocolType::Kitty
            }
        }
        ImageMode::Kitty => ProtocolType::Kitty,
        ImageMode::Iterm2 => ProtocolType::Iterm2,
        ImageMode::Sixel => ProtocolType::Sixel,
        ImageMode::Auto | ImageMode::Off => unreachable!(),
    };

    picker.set_protocol_type(forced_protocol);
    Some(picker)
}

fn query_terminal_picker() -> Option<Picker> {
    let options = QueryStdioOptions {
        timeout_ms: STDIO_QUERY_TIMEOUT_MS,
        ..Default::default()
    };
    Picker::from_query_stdio_with_options(options).ok()
}

/// Emits a silent Kitty Graphics Protocol delete-all command (`a=d,d=A,q=2`) to wipe any
/// displayed placements and free terminal image memory. No-op for non-Kitty protocols.
pub fn write_clear_graphics(
    writer: &mut impl Write,
    is_kitty: bool,
    is_tmux: bool,
) -> io::Result<()> {
    if !is_kitty {
        return Ok(());
    }
    if is_tmux {
        writer.write_all(b"\x1bPtmux;\x1b\x1b_Ga=d,d=A,q=2\x1b\x1b\\\x1b\\")?;
    } else {
        writer.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")?;
    }
    writer.flush()
}

/// Decodes a raster image (PNG, JPEG, first frame of GIF, or WebP) with strict dimension and
/// decoder memory limits configured BEFORE decoding to guard against decompression bombs.
pub fn decode_raster_image(bytes: &[u8]) -> Result<DynamicImage, ImageDecodeError> {
    decode_raster_image_with_limits(bytes, MAX_IMAGE_DIMENSION, MAX_DECODER_ALLOC_BYTES)
}

fn decode_raster_image_with_limits(
    bytes: &[u8],
    max_dimension: u32,
    max_alloc: u64,
) -> Result<DynamicImage, ImageDecodeError> {
    if bytes.is_empty() {
        return Err(ImageDecodeError::Decode("puste dane obrazu".to_string()));
    }

    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| ImageDecodeError::Decode(e.to_string()))?;

    match reader.format() {
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP) => {}
        Some(other) => {
            return Err(ImageDecodeError::UnsupportedFormat(format!("{other:?}")));
        }
        None => {
            return Err(ImageDecodeError::UnsupportedFormat(
                "nieznany format".to_string(),
            ));
        }
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(max_dimension);
    limits.max_image_height = Some(max_dimension);
    limits.max_alloc = Some(max_alloc);
    reader.limits(limits);

    let img = reader.decode().map_err(|err| match err {
        image::ImageError::Limits(limit_err) => ImageDecodeError::TooLarge(limit_err.to_string()),
        other => ImageDecodeError::Decode(other.to_string()),
    })?;

    if img.width() == 0 || img.height() == 0 {
        return Err(ImageDecodeError::Decode("zerowe wymiary obrazu".to_string()));
    }

    if img.width() > MAX_STORED_PIXEL_DIM || img.height() > MAX_STORED_PIXEL_DIM {
        Ok(img.resize(
            MAX_STORED_PIXEL_DIM,
            MAX_STORED_PIXEL_DIM,
            FilterType::Triangle,
        ))
    } else {
        Ok(img)
    }
}

struct EncodedProtocol {
    max_cols: u16,
    protocol_gen: u64,
    size: Size,
    sliced: SlicedProtocol,
    approx_bytes: usize,
}

enum CacheState {
    Ready {
        image: Arc<DynamicImage>,
        image_bytes: usize,
        encoded: Option<EncodedProtocol>,
    },
    Failed,
}

struct CacheEntry {
    state: CacheState,
    last_used: u64,
}

impl CacheEntry {
    fn approx_bytes(&self) -> usize {
        match &self.state {
            CacheState::Ready {
                image_bytes,
                encoded,
                ..
            } => image_bytes.saturating_add(encoded.as_ref().map_or(0, |e| e.approx_bytes)),
            CacheState::Failed => 0,
        }
    }
}

struct ImageJob {
    url: Url,
    max_cols: u16,
    protocol_gen: u64,
    existing_image: Option<Arc<DynamicImage>>,
}

struct ImageJobResult {
    url: Url,
    max_cols: u16,
    protocol_gen: u64,
    outcome: Result<(Arc<DynamicImage>, SlicedProtocol), String>,
}

/// Manages asynchronous image fetching, safe decoding, protocol encoding, and bounded LRU cache.
pub struct ImageManager {
    picker: Option<Picker>,
    disabled_by_flag: bool,
    enabled: bool,
    client: Option<Arc<HttpClient>>,
    protocol_gen: u64,
    tick: u64,
    entries: HashMap<Url, CacheEntry>,
    total_bytes: usize,
    max_cached_images: usize,
    max_cache_bytes: usize,
    in_flight: HashSet<(Url, u16, u64)>,
    pending: VecDeque<ImageJob>,
    active_workers: usize,
    tx: mpsc::Sender<ImageJobResult>,
    rx: mpsc::Receiver<ImageJobResult>,
}

impl ImageManager {
    pub fn new(
        picker: Option<Picker>,
        disabled_by_flag: bool,
        client: Option<Arc<HttpClient>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let enabled = picker.is_some();
        Self {
            picker,
            disabled_by_flag,
            enabled,
            client,
            protocol_gen: 1,
            tick: 0,
            entries: HashMap::new(),
            total_bytes: 0,
            max_cached_images: MAX_CACHED_IMAGES,
            max_cache_bytes: MAX_CACHE_BYTES,
            in_flight: HashSet::new(),
            pending: VecDeque::new(),
            active_workers: 0,
            tx,
            rx,
        }
    }

    pub fn set_client(&mut self, client: Arc<HttpClient>) {
        self.client = Some(client);
    }

    pub fn is_supported(&self) -> bool {
        self.picker.is_some()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled && self.picker.is_some()
    }

    pub fn is_kitty(&self) -> bool {
        self.picker
            .as_ref()
            .is_some_and(|p| p.protocol_type() == ProtocolType::Kitty)
    }

    pub fn is_tmux(&self) -> bool {
        self.picker.as_ref().is_some_and(Picker::tmux_detected)
    }

    pub fn toggle(&mut self) -> Result<bool, ImageToggleError> {
        if self.disabled_by_flag {
            return Err(ImageToggleError::DisabledByFlag);
        }
        if self.picker.is_none() {
            return Err(ImageToggleError::NotSupported);
        }
        self.enabled = !self.enabled;
        if !self.enabled {
            self.invalidate_transmissions();
        }
        Ok(self.enabled)
    }

    pub fn disable(&mut self) {
        self.enabled = false;
        self.invalidate_transmissions();
    }

    /// Invalidates all encoded protocols so Kitty images will be freshly re-transmitted
    /// (e.g. after `mpv` or after clearing terminal graphics), while keeping decoded images cached.
    pub fn invalidate_transmissions(&mut self) {
        self.protocol_gen = self.protocol_gen.wrapping_add(1);
        self.pending.clear();
        for entry in self.entries.values_mut() {
            if let CacheState::Ready { encoded, .. } = &mut entry.state
                && let Some(old) = encoded.take()
            {
                self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
            }
        }
    }

    /// Returns the rendered cell dimensions `(cols, rows)` if an encoded protocol for
    /// `(url, max_cols)` is ready for the current protocol generation.
    pub fn cell_size_for(&self, url: &Url, max_cols: u16) -> Option<(u16, u16)> {
        if !self.is_enabled() || max_cols == 0 {
            return None;
        }
        let entry = self.entries.get(url)?;
        if let CacheState::Ready {
            encoded: Some(enc), ..
        } = &entry.state
            && enc.max_cols == max_cols
            && enc.protocol_gen == self.protocol_gen
        {
            return Some((enc.size.width, enc.size.height));
        }
        None
    }

    /// Returns the ready [`SlicedProtocol`] for rendering and updates its LRU timestamp.
    pub fn protocol_for(&mut self, url: &Url, max_cols: u16) -> Option<&SlicedProtocol> {
        if !self.is_enabled() || max_cols == 0 {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let proto_gen = self.protocol_gen;
        let entry = self.entries.get_mut(url)?;
        entry.last_used = tick;
        if let CacheState::Ready {
            encoded: Some(enc), ..
        } = &entry.state
            && enc.max_cols == max_cols
            && enc.protocol_gen == proto_gen
        {
            return Some(&enc.sliced);
        }
        None
    }

    /// Queues background loading / re-encoding for the given visible-area image URLs.
    pub fn request_images(&mut self, urls: &[Url], max_cols: u16) {
        if !self.is_enabled() || max_cols == 0 || self.client.is_none() {
            return;
        }

        let proto_gen = self.protocol_gen;
        for url in urls {
            if !matches!(url.scheme(), "http" | "https") {
                continue;
            }

            let key = (url.clone(), max_cols, proto_gen);
            if self.in_flight.contains(&key) {
                continue;
            }

            let existing_image = if let Some(entry) = self.entries.get_mut(url) {
                self.tick = self.tick.wrapping_add(1);
                entry.last_used = self.tick;
                match &entry.state {
                    CacheState::Ready {
                        image,
                        encoded: Some(enc),
                        ..
                    } if enc.max_cols == max_cols && enc.protocol_gen == proto_gen => {
                        continue;
                    }
                    CacheState::Ready { image, .. } => Some(Arc::clone(image)),
                    CacheState::Failed => continue,
                }
            } else {
                None
            };

            self.in_flight.insert(key);
            self.pending.push_back(ImageJob {
                url: url.clone(),
                max_cols,
                protocol_gen: proto_gen,
                existing_image,
            });
        }

        self.spawn_pending_workers();
    }

    /// Drains completed background image jobs. Returns `true` if any image became ready to render.
    pub fn poll(&mut self) -> bool {
        let mut any_ready = false;
        let font_size = self
            .picker
            .as_ref()
            .map_or(FontSize::new(10, 20), Picker::font_size);

        while let Ok(res) = self.rx.try_recv() {
            self.active_workers = self.active_workers.saturating_sub(1);
            self.in_flight
                .remove(&(res.url.clone(), res.max_cols, res.protocol_gen));

            match res.outcome {
                Ok((image, sliced)) => {
                    let image_bytes = image.as_bytes().len();
                    let size = sliced.size();
                    let encoded = if res.protocol_gen == self.protocol_gen {
                        any_ready = true;
                        Some(EncodedProtocol {
                            max_cols: res.max_cols,
                            protocol_gen: res.protocol_gen,
                            size,
                            sliced,
                            approx_bytes: estimate_protocol_bytes(size, font_size),
                        })
                    } else {
                        None
                    };
                    self.insert_entry(
                        res.url,
                        CacheState::Ready {
                            image,
                            image_bytes,
                            encoded,
                        },
                    );
                }
                Err(_) => {
                    self.insert_entry(res.url, CacheState::Failed);
                }
            }
        }

        self.spawn_pending_workers();
        any_ready
    }

    fn spawn_pending_workers(&mut self) {
        let (Some(picker), Some(client)) = (self.picker.as_ref(), self.client.as_ref()) else {
            return;
        };

        while self.active_workers < MAX_CONCURRENT_WORKERS {
            let Some(job) = self.pending.pop_front() else {
                break;
            };
            if job.protocol_gen != self.protocol_gen {
                self.in_flight
                    .remove(&(job.url, job.max_cols, job.protocol_gen));
                continue;
            }

            self.active_workers += 1;
            let picker = picker.clone();
            let client = Arc::clone(client);
            let tx = self.tx.clone();

            thread::spawn(move || {
                let outcome = execute_image_job(&client, &picker, &job);
                let _ = tx.send(ImageJobResult {
                    url: job.url,
                    max_cols: job.max_cols,
                    protocol_gen: job.protocol_gen,
                    outcome,
                });
            });
        }
    }

    fn insert_entry(&mut self, url: Url, state: CacheState) {
        self.tick = self.tick.wrapping_add(1);
        let new_entry = CacheEntry {
            state,
            last_used: self.tick,
        };
        let new_bytes = new_entry.approx_bytes();

        if new_bytes > self.max_cache_bytes {
            // Single entry exceeds total cache budget; record as Failed to avoid re-fetching.
            let failed = CacheEntry {
                state: CacheState::Failed,
                last_used: self.tick,
            };
            if let Some(old) = self.entries.insert(url, failed) {
                self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes());
            }
            self.evict_if_needed(None);
            return;
        }

        if let Some(old) = self.entries.insert(url.clone(), new_entry) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes());
        }
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
        self.evict_if_needed(Some(&url));
    }

    fn evict_if_needed(&mut self, keep: Option<&Url>) {
        while self.entries.len() > self.max_cached_images || self.total_bytes > self.max_cache_bytes
        {
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| keep != Some(*k))
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone());

            let Some(victim_url) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_url) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes());
            }
        }
    }
}

fn execute_image_job(
    client: &HttpClient,
    picker: &Picker,
    job: &ImageJob,
) -> Result<(Arc<DynamicImage>, SlicedProtocol), String> {
    let image = match &job.existing_image {
        Some(cached) => Arc::clone(cached),
        None => {
            let bytes = client
                .fetch_bytes(&job.url, MAX_IMAGE_BYTES)
                .map_err(|e| e.to_string())?;
            let decoded = decode_raster_image(&bytes).map_err(|e| e.to_string())?;
            Arc::new(decoded)
        }
    };

    let target_size = Size::new(job.max_cols.max(1), MAX_IMAGE_HEIGHT_ROWS);
    let sliced = SlicedProtocol::new_with_resize(
        picker,
        (*image).clone(),
        target_size,
        Resize::Fit(Some(FilterType::Triangle)),
    )
    .map_err(|e| e.to_string())?;

    Ok((image, sliced))
}

fn estimate_protocol_bytes(size: Size, font_size: FontSize) -> usize {
    let px_w = usize::from(size.width).saturating_mul(usize::from(font_size.width));
    let px_h = usize::from(size.height).saturating_mul(usize::from(font_size.height));
    // RGBA (4 bytes/pixel) + base64 expansion (~4/3) ≈ 6 bytes/pixel conservative upper bound.
    px_w.saturating_mul(px_h).saturating_mul(6)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use std::io::Cursor;

    fn encode_test_image(w: u32, h: u32, fmt: ImageFormat) -> Vec<u8> {
        let img: DynamicImage =
            ImageBuffer::from_pixel(w, h, Rgba([200u8, 50, 100, 255])).into();
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, fmt).unwrap();
        buf.into_inner()
    }

    #[test]
    fn parses_image_mode_flag_values() {
        assert_eq!("auto".parse::<ImageMode>().unwrap(), ImageMode::Auto);
        assert_eq!("on".parse::<ImageMode>().unwrap(), ImageMode::On);
        assert_eq!("off".parse::<ImageMode>().unwrap(), ImageMode::Off);
        assert_eq!("kitty".parse::<ImageMode>().unwrap(), ImageMode::Kitty);
        assert_eq!("iterm2".parse::<ImageMode>().unwrap(), ImageMode::Iterm2);
        assert_eq!("sixel".parse::<ImageMode>().unwrap(), ImageMode::Sixel);
        assert!("ascii".parse::<ImageMode>().is_err());
    }

    #[test]
    fn decodes_png_jpeg_gif_and_webp_and_rejects_non_raster() {
        for fmt in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::WebP,
        ] {
            let bytes = encode_test_image(16, 12, fmt);
            let decoded = decode_raster_image(&bytes).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (16, 12));
        }

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"10\" height=\"10\"/></svg>";
        assert!(matches!(
            decode_raster_image(svg),
            Err(ImageDecodeError::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn enforces_dimension_and_alloc_limits_before_decoding() {
        let png = encode_test_image(64, 64, ImageFormat::Png);

        // Exceeds dimension cap (32x32).
        let err = decode_raster_image_with_limits(&png, 32, MAX_DECODER_ALLOC_BYTES).unwrap_err();
        assert!(matches!(err, ImageDecodeError::TooLarge(_)));

        // Exceeds alloc cap (64x64 RGBA = 16384 bytes, cap to 1024 bytes).
        let err = decode_raster_image_with_limits(&png, 4096, 1024).unwrap_err();
        assert!(matches!(err, ImageDecodeError::TooLarge(_)));
    }

    #[test]
    fn clear_graphics_emits_kitty_delete_only_for_kitty() {
        let mut out = Vec::new();
        write_clear_graphics(&mut out, false, false).unwrap();
        assert!(out.is_empty());

        write_clear_graphics(&mut out, true, false).unwrap();
        assert_eq!(out, b"\x1b_Ga=d,d=A,q=2\x1b\\");

        out.clear();
        write_clear_graphics(&mut out, true, true).unwrap();
        assert_eq!(out, b"\x1bPtmux;\x1b\x1b_Ga=d,d=A,q=2\x1b\x1b\\\x1b\\");
    }

    #[test]
    fn cache_evicts_lru_by_count_and_byte_budget() {
        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Kitty);
        let mut mgr = ImageManager::new(Some(picker), false, None);
        mgr.max_cached_images = 2;
        mgr.max_cache_bytes = 1024 * 1024;

        let mk_img = || {
            Arc::new(DynamicImage::from(ImageBuffer::from_pixel(
                4,
                4,
                Rgba([1u8, 2, 3, 255]),
            )))
        };

        let u1 = Url::parse("https://example.com/1.png").unwrap();
        let u2 = Url::parse("https://example.com/2.png").unwrap();
        let u3 = Url::parse("https://example.com/3.png").unwrap();

        mgr.insert_entry(
            u1.clone(),
            CacheState::Ready {
                image: mk_img(),
                image_bytes: 64,
                encoded: None,
            },
        );
        mgr.insert_entry(
            u2.clone(),
            CacheState::Ready {
                image: mk_img(),
                image_bytes: 64,
                encoded: None,
            },
        );
        // Touch u1 so u2 becomes LRU.
        mgr.entries.get_mut(&u1).unwrap().last_used = 999;

        mgr.insert_entry(
            u3.clone(),
            CacheState::Ready {
                image: mk_img(),
                image_bytes: 64,
                encoded: None,
            },
        );

        assert_eq!(mgr.entries.len(), 2);
        assert!(mgr.entries.contains_key(&u1));
        assert!(!mgr.entries.contains_key(&u2));
        assert!(mgr.entries.contains_key(&u3));

        // Now enforce tight byte cap: only one 64-byte image fits.
        mgr.max_cache_bytes = 100;
        let u4 = Url::parse("https://example.com/4.png").unwrap();
        mgr.insert_entry(
            u4.clone(),
            CacheState::Ready {
                image: mk_img(),
                image_bytes: 64,
                encoded: None,
            },
        );
        assert!(mgr.total_bytes <= 100);
        assert!(mgr.entries.contains_key(&u4));
    }

    #[test]
    fn background_fetch_decode_encode_and_invalidate_transmissions() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::{Duration, Instant};

        let png = encode_test_image(40, 40, ImageFormat::Png);
        let png_for_server = png.clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    png_for_server.len()
                );
                let _ = s.write_all(header.as_bytes());
                let _ = s.write_all(&png_for_server);
            }
        });

        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Kitty);
        let client = Arc::new(HttpClient::new().unwrap());
        let mut mgr = ImageManager::new(Some(picker), false, Some(client));

        let url = Url::parse(&format!("http://{addr}/pic.png")).unwrap();
        mgr.request_images(std::slice::from_ref(&url), 40);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !mgr.poll() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        let size = mgr.cell_size_for(&url, 40).expect("image should be encoded");
        assert!(size.0 >= 1 && size.1 >= 1);
        assert!(mgr.protocol_for(&url, 40).is_some());

        // After invalidating transmissions (e.g. post-mpv), protocol is cleared but re-encodes
        // from cached DynamicImage without any new HTTP request!
        mgr.invalidate_transmissions();
        assert!(mgr.cell_size_for(&url, 40).is_none());

        mgr.request_images(std::slice::from_ref(&url), 40);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !mgr.poll() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(mgr.cell_size_for(&url, 40).is_some());

        let _ = server.join();
    }
}
