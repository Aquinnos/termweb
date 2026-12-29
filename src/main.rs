mod app;
mod engine;
mod layout;
mod media;
mod net;
mod sanitize;
mod ui;
mod youtube;

use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crossterm::cursor;
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use url::Url;

use crate::app::App;
use crate::engine::static_html::StaticHtml;
use crate::media::{MediaError, MediaKind, TermEnv, VideoMode};
use crate::sanitize::sanitize_inline;

const USAGE: &str = "Użycie: termweb [--video drm|kitty|sixel|tct] [adres]";

#[derive(Debug, Default, PartialEq, Eq)]
struct CliArgs {
    video_mode: Option<VideoMode>,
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

    let engine = match StaticHtml::new() {
        Ok(engine) => Arc::new(engine),
        Err(err) => {
            eprintln!(
                "Błąd inicjalizacji klienta HTTP: {}",
                sanitize_inline(&err.to_string())
            );
            return ExitCode::FAILURE;
        }
    };

    let mut app = App::new(engine);
    if let Some(url) = initial_url {
        app.open_url(url);
    }

    // ratatui::init() installs a panic hook that calls ratatui::restore().
    let mut terminal = ratatui::init();
    let run_result = run_loop(&mut terminal, &mut app, video_mode, &term_env);
    ratatui::restore();

    if let Err(err) = run_result {
        eprintln!("Błąd terminala: {}", sanitize_inline(&err.to_string()));
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    video_mode: VideoMode,
    term_env: &TermEnv,
) -> io::Result<()> {
    loop {
        app.poll_loads();

        if let Some(pending) = app.take_pending_play() {
            let play_result = play_with_suspended_tui(
                terminal,
                &pending.url,
                pending.kind,
                video_mode,
                term_env,
            )?;
            app.finish_play(&pending.url, play_result);
        }

        terminal.draw(|frame| ui::render(frame, app))?;

        if event::poll(Duration::from_millis(50))?
            && let Event::Key(key) = event::read()?
        {
            app.handle_key(key);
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
) -> io::Result<Result<(), MediaError>> {
    let mut stdout = io::stdout();
    disable_raw_mode()?;
    execute!(stdout, LeaveAlternateScreen, cursor::Show)?;

    let play_result = run_with_caught_sigint(|| media::play(url, kind, mode, env));

    execute!(stdout, EnterAlternateScreen)?;
    enable_raw_mode()?;
    terminal.clear()?;

    // Discard any key presses buffered while mpv owned the terminal.
    while event::poll(Duration::ZERO)? {
        let _ = event::read()?;
    }

    Ok(play_result)
}

/// Catches SIGINT in termweb for the duration of `f` using a custom signal
/// handler (not `SIG_IGN`), so child processes like `mpv` inherit `SIG_DFL`
/// after `exec` and still terminate normally on Ctrl+C.
#[cfg(unix)]
fn run_with_caught_sigint<T>(f: impl FnOnce() -> T) -> T {
    use std::sync::atomic::AtomicBool;

    struct SigGuard(Option<signal_hook::SigId>);
    impl Drop for SigGuard {
        fn drop(&mut self) {
            if let Some(id) = self.0.take() {
                signal_hook::low_level::unregister(id);
            }
        }
    }

    let flag = Arc::new(AtomicBool::new(false));
    let _guard = SigGuard(signal_hook::flag::register(signal_hook::consts::SIGINT, flag).ok());
    f()
}

#[cfg(not(unix))]
fn run_with_caught_sigint<T>(f: impl FnOnce() -> T) -> T {
    f()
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
                initial_address: Some("https://example.com".to_owned()),
            }
        );
        assert_eq!(
            parse_args(["https://example.com", "--video=tct"]).unwrap(),
            CliArgs {
                video_mode: Some(VideoMode::Tct),
                initial_address: Some("https://example.com".to_owned()),
            }
        );
        assert_eq!(
            parse_args(["--video", "drm"]).unwrap(),
            CliArgs {
                video_mode: Some(VideoMode::Drm),
                initial_address: None,
            }
        );
        assert_eq!(
            parse_args(["--video=sixel"]).unwrap(),
            CliArgs {
                video_mode: Some(VideoMode::Sixel),
                initial_address: None,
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
