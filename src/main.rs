mod app;
mod engine;
mod layout;
mod media;
mod net;
mod sanitize;
mod storage;
mod ui;
mod youtube;

use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::cursor;
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use url::Url;

use crate::app::App;
use crate::engine::firefox::FirefoxEngine;
use crate::engine::static_html::StaticHtml;
use crate::media::{MediaError, MediaKind, TermEnv, VideoMode};
use crate::net::CookieJar;
use crate::sanitize::sanitize_inline;

const USAGE: &str = "Użycie: termweb [--video drm|kitty|sixel|tct] [--js] [adres]";

#[derive(Debug, Default, PartialEq, Eq)]
struct CliArgs {
    video_mode: Option<VideoMode>,
    js_mode: bool,
    initial_address: Option<String>,
}

fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs::default();
    let mut iter = args.into_iter();
    let mut positional_only = false;

    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();

        if !positional_only && arg == "--" {
            positional_only = true;
            continue;
        }

        if !positional_only && arg == "--video" {
            let Some(val) = iter.next() else {
                return Err(format!("Brak wartości dla --video.\n{USAGE}"));
            };
            let mode = val
                .as_ref()
                .parse::<VideoMode>()
                .map_err(|err| format!("{err}\n{USAGE}"))?;
            parsed.video_mode = Some(mode);
            continue;
        }

        if !positional_only
            && let Some(val) = arg.strip_prefix("--video=")
        {
            let mode = val
                .parse::<VideoMode>()
                .map_err(|err| format!("{err}\n{USAGE}"))?;
            parsed.video_mode = Some(mode);
            continue;
        }

        if !positional_only && arg == "--js" {
            parsed.js_mode = true;
            continue;
        }

        if !positional_only && arg.starts_with('-') {
            return Err(format!("Nieznana opcja: {}\n{USAGE}", sanitize_inline(arg)));
        }

        if parsed.initial_address.is_some() {
            return Err(format!(
                "Za dużo argumentów: {}\n{USAGE}",
                sanitize_inline(arg)
            ));
        }
        parsed.initial_address = Some(arg.to_owned());
    }

    Ok(parsed)
}

fn main() -> ExitCode {
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("Błąd: {err}");
            return ExitCode::FAILURE;
        }
    };

    let initial_url = match cli.initial_address {
        Some(arg) => match net::parse_address_or_search(&arg) {
            Ok(url) => Some(url),
            Err(err) => {
                eprintln!("Błąd: {}", sanitize_inline(&err.to_string()));
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let term_env = TermEnv::from_env();
    let video_mode = media::detect_mode(cli.video_mode, &term_env);

    let (cookies, cookies_save_path, cookie_startup_error) = load_initial_cookies();

    let static_engine = match StaticHtml::with_cookies(Arc::clone(&cookies)) {
        Ok(engine) => Arc::new(engine),
        Err(err) => {
            eprintln!(
                "Błąd inicjalizacji klienta HTTP: {}",
                sanitize_inline(&err.to_string())
            );
            return ExitCode::FAILURE;
        }
    };
    let firefox_engine = Arc::new(FirefoxEngine::new());

    let signals = register_termination_signals();
    let bookmarks_path = storage::default_bookmarks_path().ok();
    let history_path = storage::default_history_path().ok();
    let download_dir = net::default_download_dir().ok();

    let mut app = App::with_engines(
        Arc::clone(&static_engine) as Arc<dyn crate::engine::Engine>,
        Arc::clone(&firefox_engine) as Arc<dyn crate::engine::Engine>,
        cli.js_mode,
        bookmarks_path,
    );
    app.set_history_path(history_path);
    app.set_downloader(static_engine.client(), download_dir);
    if let Some(url) = initial_url {
        app.open_url(url);
    }
    if let Some(err_msg) = cookie_startup_error {
        app.set_cookie_warning(err_msg);
    }

    // ratatui::init() installs a panic hook that calls ratatui::restore().
    // Wrap it so mouse capture is also disabled on panic before leaving the alternate screen.
    let mut terminal = ratatui::init();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableMouseCapture);
        prev_hook(info);
    }));
    if app.mouse_capture {
        let _ = execute!(io::stdout(), EnableMouseCapture);
    }

    let run_result = run_loop(&mut terminal, &mut app, video_mode, &term_env, &signals);
    app.cancel_active_download_for_exit();
    restore_terminal();
    firefox_engine.shutdown();

    if let Some(ref path) = cookies_save_path
        && let Err(err) = static_engine.save_cookies(path)
    {
        eprintln!("Błąd zapisu cookies: {}", sanitize_inline(&err.to_string()));
    }

    if let Err(err) = run_result {
        eprintln!("Błąd terminala: {}", sanitize_inline(&err.to_string()));
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

/// Loads persistent cookies at startup.
///
/// If the cookie file is corrupted, returns a fresh in-memory jar, `None` for the save path
/// (so the corrupted file is NOT overwritten on exit), and a visible Polish error message.
fn load_initial_cookies() -> (Arc<CookieJar>, Option<std::path::PathBuf>, Option<String>) {
    match net::default_cookies_path() {
        Ok(path) => match CookieJar::load(&path) {
            Ok(jar) => (Arc::new(jar), Some(path), None),
            Err(err) => (
                Arc::new(CookieJar::new()),
                None,
                Some(format!("Błąd cookies: {}", sanitize_inline(&err.to_string()))),
            ),
        },
        Err(err) => (
            Arc::new(CookieJar::new()),
            None,
            Some(format!("Błąd cookies: {}", sanitize_inline(&err.to_string()))),
        ),
    }
}

fn restore_terminal() {
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
}

fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    video_mode: VideoMode,
    term_env: &TermEnv,
    signals: &Signals,
) -> io::Result<()> {
    let mut mouse_enabled = app.mouse_capture;

    loop {
        if signals.terminate.load(Ordering::Relaxed) || signals.interrupt.load(Ordering::Relaxed) {
            return Ok(());
        }

        app.poll_loads();

        if let Some(pending) = app.take_pending_play() {
            let play_result = play_with_suspended_tui(
                terminal,
                &pending.url,
                pending.kind,
                video_mode,
                term_env,
                &signals.interrupt,
                mouse_enabled,
            )?;
            app.finish_play(&pending.url, play_result);
        }

        terminal.draw(|frame| ui::render(frame, app))?;

        match event::poll(Duration::from_millis(50)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) => app.handle_key(key),
                Ok(Event::Mouse(mouse)) => app.handle_mouse(mouse),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            },
            Ok(false) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }

        if app.mouse_capture != mouse_enabled {
            let mut stdout = io::stdout();
            if app.mouse_capture {
                execute!(stdout, EnableMouseCapture)?;
            } else {
                execute!(stdout, DisableMouseCapture)?;
            }
            mouse_enabled = app.mouse_capture;
        }

        if app.should_quit {
            return Ok(());
        }
    }
}

fn play_with_suspended_tui(
    terminal: &mut ratatui::DefaultTerminal,
    url: &Url,
    kind: MediaKind,
    mode: VideoMode,
    env: &TermEnv,
    interrupt: &AtomicBool,
    mouse_enabled: bool,
) -> io::Result<Result<(), MediaError>> {
    let mut stdout = io::stdout();
    if mouse_enabled {
        execute!(stdout, DisableMouseCapture)?;
    }
    disable_raw_mode()?;
    execute!(stdout, LeaveAlternateScreen, cursor::Show)?;

    // SIGINT is already caught by a custom signal-hook handler in termweb (not SIG_IGN),
    // so mpv inherits SIG_DFL after exec and handles Ctrl+C normally while termweb survives.
    let play_result = media::play(url, kind, mode, env);
    // Ctrl+C while mpv owns the terminal stops mpv, not termweb.
    interrupt.store(false, Ordering::Relaxed);

    execute!(stdout, EnterAlternateScreen)?;
    enable_raw_mode()?;
    if mouse_enabled {
        execute!(stdout, EnableMouseCapture)?;
    }
    terminal.clear()?;

    // Discard any key presses buffered while mpv owned the terminal.
    while event::poll(Duration::ZERO)? {
        let _ = event::read()?;
    }

    Ok(play_result)
}

/// SIGINT is kept apart so that Ctrl+C aimed at mpv can be discarded without
/// also dropping a termination request received during playback.
#[derive(Default)]
struct Signals {
    terminate: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
}

#[cfg(unix)]
fn register_termination_signals() -> Signals {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

    let signals = Signals::default();
    let _ = signal_hook::flag::register(SIGTERM, Arc::clone(&signals.terminate));
    let _ = signal_hook::flag::register(SIGHUP, Arc::clone(&signals.terminate));
    let _ = signal_hook::flag::register(SIGINT, Arc::clone(&signals.interrupt));
    signals
}

#[cfg(not(unix))]
fn register_termination_signals() -> Signals {
    Signals::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_empty_and_positional_args() {
        assert_eq!(parse_args::<_, &str>([]).unwrap(), CliArgs::default());
        assert_eq!(
            parse_args(["https://example.com"]).unwrap(),
            CliArgs {
                video_mode: None,
                js_mode: false,
                initial_address: Some("https://example.com".to_owned()),
            }
        );
    }

    #[test]
    fn parses_video_flag_in_both_forms_and_positions() {
        assert_eq!(
            parse_args(["--video", "kitty", "https://example.com"]).unwrap(),
            CliArgs {
                video_mode: Some(VideoMode::Kitty),
                js_mode: false,
                initial_address: Some("https://example.com".to_owned()),
            }
        );
        assert_eq!(
            parse_args(["https://example.com", "--video=tct"]).unwrap(),
            CliArgs {
                video_mode: Some(VideoMode::Tct),
                js_mode: false,
                initial_address: Some("https://example.com".to_owned()),
            }
        );
        assert_eq!(
            parse_args(["--video", "drm"]).unwrap(),
            CliArgs {
                video_mode: Some(VideoMode::Drm),
                js_mode: false,
                initial_address: None,
            }
        );
        assert_eq!(
            parse_args(["--video=sixel"]).unwrap(),
            CliArgs {
                video_mode: Some(VideoMode::Sixel),
                js_mode: false,
                initial_address: None,
            }
        );
        assert_eq!(
            parse_args(["--js", "https://example.com"]).unwrap(),
            CliArgs {
                video_mode: None,
                js_mode: true,
                initial_address: Some("https://example.com".to_owned()),
            }
        );
    }

    #[test]
    fn rejects_unknown_flags_missing_values_and_extra_args() {
        let unknown = parse_args(["--unknown"]).unwrap_err();
        assert!(unknown.contains("Nieznana opcja"));
        assert!(unknown.contains("Użycie:"));

        let missing = parse_args(["--video"]).unwrap_err();
        assert!(missing.contains("Brak wartości"));
        assert!(missing.contains("Użycie:"));

        let invalid = parse_args(["--video", "vulkan"]).unwrap_err();
        assert!(invalid.contains("Nieznany tryb wideo"));
        assert!(invalid.contains("Użycie:"));

        let extra = parse_args(["https://a.example", "https://b.example"]).unwrap_err();
        assert!(extra.contains("Za dużo argumentów"));
        assert!(extra.contains("Użycie:"));
    }
}
