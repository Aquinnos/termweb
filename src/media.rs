use std::env;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;

use url::Url;

use crate::i18n::Language;
use crate::sanitize::sanitize_inline;
use crate::youtube;

const YTDL_FORMAT_480P: &str = "bestvideo[height<=480]+bestaudio/best[height<=480]/best";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoMode {
    Drm,
    Kitty,
    Sixel,
    Tct,
}

impl VideoMode {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoMode::Drm => "drm",
            VideoMode::Kitty => "kitty",
            VideoMode::Sixel => "sixel",
            VideoMode::Tct => "tct",
        }
    }

    pub fn all() -> &'static [VideoMode] {
        &[
            VideoMode::Drm,
            VideoMode::Kitty,
            VideoMode::Sixel,
            VideoMode::Tct,
        ]
    }
}

impl FromStr for VideoMode {
    type Err = MediaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "drm" => Ok(VideoMode::Drm),
            "kitty" => Ok(VideoMode::Kitty),
            "sixel" => Ok(VideoMode::Sixel),
            "tct" => Ok(VideoMode::Tct),
            other => Err(MediaError::InvalidMode(sanitize_inline(other))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Image,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermEnv {
    pub term: Option<String>,
    pub term_program: Option<String>,
    pub colorterm: Option<String>,
    pub kitty_window_id: bool,
    pub ssh: bool,
    pub display: bool,
    pub wayland: bool,
}

impl TermEnv {
    pub fn from_env() -> Self {
        Self {
            term: env::var("TERM").ok().filter(|v| !v.is_empty()),
            term_program: env::var("TERM_PROGRAM").ok().filter(|v| !v.is_empty()),
            colorterm: env::var("COLORTERM").ok().filter(|v| !v.is_empty()),
            kitty_window_id: env::var_os("KITTY_WINDOW_ID").is_some_and(|v| !v.is_empty()),
            ssh: env::var_os("SSH_CONNECTION").is_some()
                || env::var_os("SSH_TTY").is_some()
                || env::var_os("SSH_CLIENT").is_some(),
            display: env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()),
            wayland: env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
        }
    }
}

#[derive(Debug)]
pub enum MediaError {
    InvalidMode(String),
    UnsupportedScheme(String),
    MpvNotFound,
    Io(io::Error),
    MpvFailed {
        code: Option<i32>,
        missing_deno_for_youtube: bool,
    },
}

impl MediaError {
    pub fn localized(&self, lang: Language) -> String {
        match (lang, self) {
            (Language::En, MediaError::InvalidMode(mode)) => format!(
                "Unknown video mode: {} (allowed: drm, kitty, sixel, tct)",
                sanitize_inline(mode)
            ),
            (Language::Pl, MediaError::InvalidMode(mode)) => format!(
                "Nieznany tryb wideo: {} (dozwolone: drm, kitty, sixel, tct)",
                sanitize_inline(mode)
            ),
            (Language::En, MediaError::UnsupportedScheme(scheme)) => format!(
                "Unsupported media URL scheme: {} (allowed: http, https)",
                sanitize_inline(scheme)
            ),
            (Language::Pl, MediaError::UnsupportedScheme(scheme)) => format!(
                "Nieobsługiwany schemat URL dla multimediów: {} (dozwolone: http, https)",
                sanitize_inline(scheme)
            ),
            (Language::En, MediaError::MpvNotFound) => "mpv not found in PATH".to_owned(),
            (Language::Pl, MediaError::MpvNotFound) => {
                "Nie znaleziono programu mpv w PATH".to_owned()
            }
            (Language::En, MediaError::Io(err)) => format!(
                "Failed to launch mpv: {}",
                sanitize_inline(&err.to_string())
            ),
            (Language::Pl, MediaError::Io(err)) => format!(
                "Nie udało się uruchomić mpv: {}",
                sanitize_inline(&err.to_string())
            ),
            (
                Language::En,
                MediaError::MpvFailed {
                    code,
                    missing_deno_for_youtube,
                },
            ) => {
                let mut msg = match code {
                    Some(c) => format!("mpv exited with error (code {c})"),
                    None => "mpv was terminated by signal".to_owned(),
                };
                if *missing_deno_for_youtube {
                    msg.push_str(". YouTube playback requires deno in PATH (deno not found)");
                }
                msg
            }
            (
                Language::Pl,
                MediaError::MpvFailed {
                    code,
                    missing_deno_for_youtube,
                },
            ) => {
                let mut msg = match code {
                    Some(c) => format!("mpv zakończył się błędem (kod {c})"),
                    None => "mpv został przerwany sygnałem".to_owned(),
                };
                if *missing_deno_for_youtube {
                    msg.push_str(
                        ". Do odtwarzania YouTube wymagany jest deno w PATH (nie znaleziono deno)",
                    );
                }
                msg
            }
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.localized(Language::En))
    }
}

impl std::error::Error for MediaError {}

pub fn detect_mode(forced: Option<VideoMode>, env: &TermEnv) -> VideoMode {
    if let Some(mode) = forced {
        return mode;
    }

    if !env.ssh && !env.display && !env.wayland && env.term.as_deref() == Some("linux") {
        VideoMode::Drm
    } else if is_kitty_capable(env) {
        VideoMode::Kitty
    } else {
        VideoMode::Tct
    }
}

pub fn build_mpv_args(
    url: &Url,
    kind: MediaKind,
    mode: VideoMode,
    env: &TermEnv,
) -> Result<Vec<String>, MediaError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(MediaError::UnsupportedScheme(sanitize_inline(url.scheme())));
    }

    let mut args = Vec::with_capacity(8);
    args.push(format!("--vo={}", mode.as_str()));
    // Suppress status line and console messages so they do not corrupt tct output,
    // while keeping --terminal=yes so keyboard controls stay active.
    args.push("--really-quiet".to_owned());

    if mode == VideoMode::Tct && !has_truecolor(env) {
        args.push("--vo-tct-256=yes".to_owned());
    }

    match kind {
        MediaKind::Video => {
            // The fast profile aliases badly when tct scales down to a few dozen pixels.
            if mode != VideoMode::Tct {
                args.push("--profile=sw-fast".to_owned());
            }
            args.push(format!("--ytdl-format={YTDL_FORMAT_480P}"));
        }
        MediaKind::Image => {
            args.push("--ytdl=no".to_owned());
            args.push("--image-display-duration=inf".to_owned());
        }
    }

    args.push("--".to_owned());
    args.push(url.as_str().to_owned());
    Ok(args)
}

/// Blocks until mpv finishes playing the given media URL.
pub fn play(
    url: &Url,
    kind: MediaKind,
    mode: VideoMode,
    env: &TermEnv,
) -> Result<(), MediaError> {
    let args = build_mpv_args(url, kind, mode, env)?;

    let status = Command::new("mpv")
        .args(&args)
        .status()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                MediaError::MpvNotFound
            } else {
                MediaError::Io(err)
            }
        })?;

    // Exit code 4 or direct SIGINT means user interrupted playback, not an error.
    if status.success() || is_user_interrupt(&status) {
        return Ok(());
    }

    let missing_deno_for_youtube = youtube::is_youtube_url(url) && !is_in_path("deno");
    Err(MediaError::MpvFailed {
        code: status.code(),
        missing_deno_for_youtube,
    })
}

fn is_user_interrupt(status: &std::process::ExitStatus) -> bool {
    if status.code() == Some(4) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal() == Some(2) {
            return true;
        }
    }
    false
}

fn is_kitty_capable(env: &TermEnv) -> bool {
    if env.kitty_window_id {
        return true;
    }
    if let Some(term) = env.term.as_deref()
        && matches!(
            term.to_ascii_lowercase().as_str(),
            "xterm-kitty" | "xterm-ghostty" | "ghostty" | "wezterm"
        )
    {
        return true;
    }
    if let Some(prog) = env.term_program.as_deref()
        && matches!(
            prog.to_ascii_lowercase().as_str(),
            "kitty" | "ghostty" | "wezterm"
        )
    {
        return true;
    }
    false
}

fn has_truecolor(env: &TermEnv) -> bool {
    env.colorterm
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit"))
}

fn is_in_path(binary: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(binary)))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_env() -> TermEnv {
        TermEnv {
            term: None,
            term_program: None,
            colorterm: None,
            kitty_window_id: false,
            ssh: false,
            display: false,
            wayland: false,
        }
    }

    #[test]
    fn parses_video_mode_from_str() {
        assert_eq!("drm".parse::<VideoMode>().unwrap(), VideoMode::Drm);
        assert_eq!("kitty".parse::<VideoMode>().unwrap(), VideoMode::Kitty);
        assert_eq!("sixel".parse::<VideoMode>().unwrap(), VideoMode::Sixel);
        assert_eq!("tct".parse::<VideoMode>().unwrap(), VideoMode::Tct);
        assert_eq!("  KITTY ".parse::<VideoMode>().unwrap(), VideoMode::Kitty);
        assert!(matches!(
            "opengl".parse::<VideoMode>(),
            Err(MediaError::InvalidMode(_))
        ));
    }

    #[test]
    fn forced_mode_takes_precedence() {
        let tty = TermEnv {
            term: Some("linux".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(Some(VideoMode::Sixel), &tty), VideoMode::Sixel);
        assert_eq!(detect_mode(Some(VideoMode::Tct), &tty), VideoMode::Tct);
    }

    #[test]
    fn detects_local_tty_as_drm_only_without_ssh_or_gui() {
        let local_tty = TermEnv {
            term: Some("linux".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &local_tty), VideoMode::Drm);

        let ssh_tty = TermEnv {
            ssh: true,
            ..local_tty.clone()
        };
        assert_eq!(detect_mode(None, &ssh_tty), VideoMode::Tct);

        let x11_tty = TermEnv {
            display: true,
            ..local_tty.clone()
        };
        assert_eq!(detect_mode(None, &x11_tty), VideoMode::Tct);

        let wayland_tty = TermEnv {
            wayland: true,
            ..local_tty
        };
        assert_eq!(detect_mode(None, &wayland_tty), VideoMode::Tct);
    }

    #[test]
    fn detects_kitty_ghostty_and_wezterm() {
        let kitty_id = TermEnv {
            kitty_window_id: true,
            term: Some("xterm-256color".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &kitty_id), VideoMode::Kitty);

        let kitty_term = TermEnv {
            term: Some("xterm-kitty".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &kitty_term), VideoMode::Kitty);

        let ghostty_term = TermEnv {
            term: Some("xterm-ghostty".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &ghostty_term), VideoMode::Kitty);

        let ghostty_prog = TermEnv {
            term_program: Some("ghostty".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &ghostty_prog), VideoMode::Kitty);

        let wezterm_prog = TermEnv {
            term_program: Some("WezTerm".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &wezterm_prog), VideoMode::Kitty);

        let wezterm_term = TermEnv {
            term: Some("wezterm".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &wezterm_term), VideoMode::Kitty);
    }

    #[test]
    fn falls_back_to_tct_for_other_terminals() {
        let alacritty = TermEnv {
            term: Some("alacritty".to_owned()),
            colorterm: Some("truecolor".to_owned()),
            ..empty_env()
        };
        assert_eq!(detect_mode(None, &alacritty), VideoMode::Tct);
        assert_eq!(detect_mode(None, &empty_env()), VideoMode::Tct);
    }

    #[test]
    fn builds_video_args_for_tct_with_and_without_truecolor() {
        let url = Url::parse("https://www.youtube.com/watch?v=abc123").unwrap();

        let no_tc = empty_env();
        let args = build_mpv_args(&url, MediaKind::Video, VideoMode::Tct, &no_tc).unwrap();
        assert_eq!(
            args,
            vec![
                "--vo=tct",
                "--really-quiet",
                "--vo-tct-256=yes",
                &format!("--ytdl-format={YTDL_FORMAT_480P}"),
                "--",
                "https://www.youtube.com/watch?v=abc123",
            ]
        );
        assert!(!args.iter().any(|a| a.starts_with("--terminal")));

        let tc = TermEnv {
            colorterm: Some("truecolor".to_owned()),
            ..empty_env()
        };
        let args_tc = build_mpv_args(&url, MediaKind::Video, VideoMode::Tct, &tc).unwrap();
        assert!(!args_tc.contains(&"--vo-tct-256=yes".to_owned()));

        let tc_24bit = TermEnv {
            colorterm: Some("24bit".to_owned()),
            ..empty_env()
        };
        let args_24 = build_mpv_args(&url, MediaKind::Video, VideoMode::Tct, &tc_24bit).unwrap();
        assert!(!args_24.contains(&"--vo-tct-256=yes".to_owned()));
    }

    #[test]
    fn builds_image_args_without_ytdl_and_infinite_duration() {
        let url = Url::parse("https://example.com/photo.png").unwrap();
        let args = build_mpv_args(&url, MediaKind::Image, VideoMode::Kitty, &empty_env()).unwrap();
        assert_eq!(
            args,
            vec![
                "--vo=kitty",
                "--really-quiet",
                "--ytdl=no",
                "--image-display-duration=inf",
                "--",
                "https://example.com/photo.png",
            ]
        );
    }

    #[test]
    fn rejects_non_http_urls() {
        let file_url = Url::parse("file:///etc/passwd").unwrap();
        assert!(matches!(
            build_mpv_args(&file_url, MediaKind::Video, VideoMode::Tct, &empty_env()),
            Err(MediaError::UnsupportedScheme(_))
        ));

        let ftp_url = Url::parse("ftp://example.com/video.mp4").unwrap();
        assert!(matches!(
            build_mpv_args(&ftp_url, MediaKind::Image, VideoMode::Drm, &empty_env()),
            Err(MediaError::UnsupportedScheme(_))
        ));
    }

    #[test]
    fn mpv_failed_message_mentions_missing_deno_only_when_applicable() {
        let with_deno_hint = MediaError::MpvFailed {
            code: Some(2),
            missing_deno_for_youtube: true,
        }
        .to_string();
        assert!(with_deno_hint.contains("deno"));

        let without_deno_hint = MediaError::MpvFailed {
            code: Some(2),
            missing_deno_for_youtube: false,
        }
        .to_string();
        assert!(!without_deno_hint.contains("deno"));
    }
}
