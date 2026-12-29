use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::i18n::Language;
use crate::images::ImageMode;
use crate::media::VideoMode;
use crate::net::{DEFAULT_SEARCH_TEMPLATE, validate_search_template};
use crate::sanitize::sanitize_inline;

pub const SETTINGS_PAGE_URL: &str = "termweb://settings";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub language: Language,
    pub search_template: String,
    pub image_mode: ImageMode,
    pub mouse_capture: bool,
    pub default_js_mode: bool,
    pub video_mode: Option<VideoMode>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: Language::En,
            search_template: DEFAULT_SEARCH_TEMPLATE.to_owned(),
            image_mode: ImageMode::Auto,
            mouse_capture: true,
            default_js_mode: false,
            video_mode: None,
        }
    }
}

#[derive(Debug)]
pub enum SettingsError {
    NoConfigDir,
    Io(io::Error),
    Corrupted { path: PathBuf, detail: String },
}

impl SettingsError {
    pub fn localized(&self, lang: Language) -> String {
        match (lang, self) {
            (Language::En, SettingsError::NoConfigDir) => {
                "Cannot determine config directory (XDG_CONFIG_HOME and HOME are unset)".to_owned()
            }
            (Language::Pl, SettingsError::NoConfigDir) => {
                "Nie można ustalić katalogu konfiguracji (brak XDG_CONFIG_HOME i HOME)".to_owned()
            }
            (Language::En, SettingsError::Io(err)) => {
                format!(
                    "Failed to read/write settings: {}",
                    sanitize_inline(&err.to_string())
                )
            }
            (Language::Pl, SettingsError::Io(err)) => {
                format!(
                    "Błąd zapisu/odczytu ustawień: {}",
                    sanitize_inline(&err.to_string())
                )
            }
            (Language::En, SettingsError::Corrupted { path, detail }) => format!(
                "Corrupted settings file ({}): {}",
                sanitize_inline(&path.display().to_string()),
                sanitize_inline(detail)
            ),
            (Language::Pl, SettingsError::Corrupted { path, detail }) => format!(
                "Uszkodzony plik ustawień ({}): {}",
                sanitize_inline(&path.display().to_string()),
                sanitize_inline(detail)
            ),
        }
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.localized(Language::En))
    }
}

impl std::error::Error for SettingsError {}

/// Returns the default config file path:
/// `$XDG_CONFIG_HOME/termweb/config.json` or `~/.config/termweb/config.json`.
pub fn default_settings_path() -> Result<PathBuf, SettingsError> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("termweb").join("config.json"));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".config")
            .join("termweb")
            .join("config.json"));
    }
    Err(SettingsError::NoConfigDir)
}

/// Loads settings from `path`.
///
/// A missing file yields `Settings::default()`. Any malformed JSON, wrong field type,
/// unknown enum value, or invalid search template returns `SettingsError::Corrupted`
/// without modifying the file.
pub fn load_settings(path: &Path) -> Result<Settings, SettingsError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(err) => return Err(SettingsError::Io(err)),
    };

    let root: Value =
        serde_json::from_slice(&bytes).map_err(|err| SettingsError::Corrupted {
            path: path.to_path_buf(),
            detail: err.to_string(),
        })?;

    let Some(obj) = root.as_object() else {
        return Err(SettingsError::Corrupted {
            path: path.to_path_buf(),
            detail: "expected JSON object".to_owned(),
        });
    };

    let mut settings = Settings::default();

    if let Some(val) = obj.get("language") {
        let Some(raw) = val.as_str() else {
            return Err(corrupted(path, "language must be a string"));
        };
        settings.language = raw
            .parse::<Language>()
            .map_err(|_| corrupted(path, &format!("unknown language: {}", sanitize_inline(raw))))?;
    }

    if let Some(val) = obj.get("search_template") {
        let Some(raw) = val.as_str() else {
            return Err(corrupted(path, "search_template must be a string"));
        };
        let cleaned = sanitize_inline(raw).trim().to_owned();
        validate_search_template(&cleaned).map_err(|err| {
            corrupted(
                path,
                &format!("invalid search_template: {}", err.localized(Language::En)),
            )
        })?;
        settings.search_template = cleaned;
    }

    if let Some(val) = obj.get("image_mode") {
        let Some(raw) = val.as_str() else {
            return Err(corrupted(path, "image_mode must be a string"));
        };
        settings.image_mode = raw
            .parse::<ImageMode>()
            .map_err(|_| corrupted(path, &format!("unknown image_mode: {}", sanitize_inline(raw))))?;
    }

    if let Some(val) = obj.get("mouse_capture") {
        let Some(b) = val.as_bool() else {
            return Err(corrupted(path, "mouse_capture must be a boolean"));
        };
        settings.mouse_capture = b;
    }

    if let Some(val) = obj.get("default_js_mode") {
        let Some(b) = val.as_bool() else {
            return Err(corrupted(path, "default_js_mode must be a boolean"));
        };
        settings.default_js_mode = b;
    }

    if let Some(val) = obj.get("video_mode") {
        let Some(raw) = val.as_str() else {
            return Err(corrupted(path, "video_mode must be a string"));
        };
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized == "auto" {
            settings.video_mode = None;
        } else {
            settings.video_mode = Some(normalized.parse::<VideoMode>().map_err(|_| {
                corrupted(path, &format!("unknown video_mode: {}", sanitize_inline(raw)))
            })?);
        }
    }

    Ok(settings)
}

fn corrupted(path: &Path, detail: &str) -> SettingsError {
    SettingsError::Corrupted {
        path: path.to_path_buf(),
        detail: detail.to_owned(),
    }
}

/// Atomically writes `settings` to `path` with mode `0600` on Unix.
pub fn save_settings(path: &Path, settings: &Settings) -> Result<(), SettingsError> {
    let parent = path.parent().ok_or_else(|| {
        SettingsError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "settings path has no parent directory",
        ))
    })?;
    fs::create_dir_all(parent).map_err(SettingsError::Io)?;

    let video_str = settings
        .video_mode
        .map_or("auto", VideoMode::as_str);

    let payload = json!({
        "language": settings.language.code(),
        "search_template": sanitize_inline(&settings.search_template),
        "image_mode": settings.image_mode.as_str(),
        "mouse_capture": settings.mouse_capture,
        "default_js_mode": settings.default_js_mode,
        "video_mode": video_str,
    });

    let mut encoded = serde_json::to_vec_pretty(&payload)
        .map_err(|err| SettingsError::Io(io::Error::other(err)))?;
    encoded.push(b'\n');

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".config.json.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }

        file.write_all(&encoded)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(SettingsError::Io(err));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "termweb-settings-test-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_loads_defaults() {
        let dir = temp_dir("missing");
        let path = dir.join("config.json");
        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded, Settings::default());
        assert_eq!(loaded.language, Language::En);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrips_atomically_with_0600() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("sub").join("config.json");
        let s = Settings {
            language: Language::Pl,
            search_template: "https://example.com/search?q={}".to_owned(),
            image_mode: ImageMode::Kitty,
            mouse_capture: false,
            default_js_mode: true,
            video_mode: Some(VideoMode::Sixel),
        };
        save_settings(&path, &s).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded, s);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_or_invalid_settings_returns_error_without_modifying_file() {
        let dir = temp_dir("corrupt");
        let path = dir.join("config.json");

        fs::write(&path, b"{broken").unwrap();
        assert!(matches!(
            load_settings(&path),
            Err(SettingsError::Corrupted { .. })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{broken");

        fs::write(&path, br#"{"search_template": "javascript:alert({})"}"#).unwrap();
        assert!(matches!(
            load_settings(&path),
            Err(SettingsError::Corrupted { .. })
        ));

        fs::write(&path, br#"{"search_template": "https://example.com/no-placeholder"}"#).unwrap();
        assert!(matches!(
            load_settings(&path),
            Err(SettingsError::Corrupted { .. })
        ));

        fs::write(&path, br#"{"language": "de"}"#).unwrap();
        assert!(matches!(
            load_settings(&path),
            Err(SettingsError::Corrupted { .. })
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
