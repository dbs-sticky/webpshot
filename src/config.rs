use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const APP_NAME: &str = "WebPShot";
pub const DEFAULT_WEBP_EFFORT: u8 = 1;
pub const DEFAULT_FINAL_WEBP_EFFORT: u8 = 6;
pub const DEFAULT_LOSSY_QUALITY: u8 = 90;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hotkey: String,
    pub clipboard_hotkey: String,
    pub lossy_quality: u8,
    pub webp_effort: u8,
    pub final_webp_effort: u8,
    pub preview_after_capture: bool,
    pub auto_convert_clipboard: bool,
    pub notifications: bool,
    pub notification_sound: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "ctrl+alt+w".to_string(),
            clipboard_hotkey: "ctrl+alt+v".to_string(),
            lossy_quality: DEFAULT_LOSSY_QUALITY,
            webp_effort: DEFAULT_WEBP_EFFORT,
            final_webp_effort: DEFAULT_FINAL_WEBP_EFFORT,
            preview_after_capture: true,
            auto_convert_clipboard: false,
            notifications: true,
            notification_sound: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome {
    /// Config loaded from disk (or newly written default if no file existed).
    Loaded {
        config: Config,
        mtime: Option<SystemTime>,
    },
    /// File existed on disk but could not be read or parsed; defaults are returned in memory
    /// and the user's file is preserved untouched on disk.
    InvalidOnDisk {
        config: Config,
        mtime: Option<SystemTime>,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadOutcome {
    Unchanged,
    Reloaded {
        config: Config,
        mtime: Option<SystemTime>,
    },
    Failed {
        mtime: Option<SystemTime>,
        error: String,
    },
}

impl Config {
    pub fn config_dir() -> PathBuf {
        let base = env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join(APP_NAME)
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.toml")
    }

    /// Load config from `%APPDATA%\WebPShot\config.toml`, creating a commented default if absent.
    pub fn load() -> LoadOutcome {
        Self::load_from(&Self::config_path())
    }

    /// Load config from an explicit path (testable without touching live user config).
    pub fn load_from(path: &Path) -> LoadOutcome {
        if path.exists() {
            let mtime = file_mtime(path);
            match Self::read_and_parse(path) {
                Ok(cfg) => LoadOutcome::Loaded { config: cfg, mtime },
                Err(error) => LoadOutcome::InvalidOnDisk {
                    config: Self::default(),
                    mtime,
                    error,
                },
            }
        } else {
            let cfg = Self::default();
            let _ = cfg.save_to(path);
            let mtime = file_mtime(path);
            LoadOutcome::Loaded { config: cfg, mtime }
        }
    }

    /// Reload config from `path` if modified since `last_mtime`, or unconditionally if `force` is true.
    /// Never overwrites an invalid file on disk.
    pub fn reload_from(path: &Path, last_mtime: Option<SystemTime>, force: bool) -> ReloadOutcome {
        let current_mtime = file_mtime(path);
        if !force && (current_mtime.is_none() || current_mtime == last_mtime) {
            return ReloadOutcome::Unchanged;
        }
        match Self::read_and_parse(path) {
            Ok(config) => ReloadOutcome::Reloaded {
                config,
                mtime: current_mtime,
            },
            Err(error) => ReloadOutcome::Failed {
                mtime: current_mtime,
                error,
            },
        }
    }

    /// Persist config to `%APPDATA%\WebPShot\config.toml`, refusing to overwrite if an existing
    /// file on disk currently contains invalid user edits.
    pub fn save_preserving_invalid_file(&self) -> Result<Option<SystemTime>, String> {
        self.save_to_preserving_invalid(&Self::config_path())
    }

    /// Persist config to `path`, refusing to silently overwrite invalid TOML already on disk.
    pub fn save_to_preserving_invalid(&self, path: &Path) -> Result<Option<SystemTime>, String> {
        if path.exists()
            && let Err(parse_err) = Self::read_and_parse(path)
        {
            return Err(format!(
                "config.toml has syntax errors and was not overwritten ({parse_err})"
            ));
        }
        self.save_to(path)
            .map_err(|e| format!("Could not write config.toml: {e}"))
    }

    /// Persist config with clear inline comments so editing in Notepad is effortless.
    pub fn save_to(&self, path: &Path) -> std::io::Result<Option<SystemTime>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = self.render_toml();
        let tmp_path = path.with_extension("toml.tmp");
        fs::write(&tmp_path, &content)?;
        if fs::rename(&tmp_path, path).is_err() {
            // Fallback on Windows if target exists and rename didn't replace
            let write_res = fs::write(path, &content);
            let _ = fs::remove_file(&tmp_path);
            write_res?;
        }
        Ok(file_mtime(path))
    }

    fn read_and_parse(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| format!("Could not read config: {e}"))?;
        let mut cfg = toml::from_str::<Config>(&raw).map_err(|e| format!("Invalid TOML: {e}"))?;
        cfg.clamp();
        Ok(cfg)
    }

    fn clamp(&mut self) {
        self.lossy_quality = self.lossy_quality.clamp(1, 100);
        self.webp_effort = self.webp_effort.clamp(0, 6);
        self.final_webp_effort = self.final_webp_effort.clamp(0, 6);
    }

    fn render_toml(&self) -> String {
        let hotkey = escape_toml_str(&self.hotkey);
        let clip_hotkey = escape_toml_str(&self.clipboard_hotkey);

        format!(
            r#"# WebPShot configuration
# Edit this file and save; use "Reload settings" in the tray menu (or reopen the menu) to apply.

# Global hotkey to start region / window-snap capture (leave "" to disable)
hotkey = "{hotkey}"

# Global hotkey to convert an image currently on the clipboard to WebP (leave "" to disable)
clipboard_hotkey = "{clip_hotkey}"

# WebP encoding: lossy quality (1-100) and effort (0 = fastest .. 6 = smallest)
# `webp_effort` is used for live preview and auto-convert (default 1).
# `final_webp_effort` is used for the high-effort final encode in the preview window (default 6).
lossy_quality = {lossy_quality}
webp_effort = {webp_effort}
final_webp_effort = {final_webp_effort}

# Open an interactive preview window with quality slider & scale pills after screen capture
# and manual clipboard convert (auto-convert clipboard always stays instant and silent)
preview_after_capture = {preview_after_capture}

# Automatically convert any image placed on the clipboard (e.g. from Win+Shift+S) into WebP
auto_convert_clipboard = {auto_convert}

# Show Windows toast notifications after capture/conversion
notifications = {notifications}
notification_sound = {sound}
"#,
            lossy_quality = self.lossy_quality,
            webp_effort = self.webp_effort,
            final_webp_effort = self.final_webp_effort,
            preview_after_capture = self.preview_after_capture,
            auto_convert = self.auto_convert_clipboard,
            notifications = self.notifications,
            sound = self.notification_sound,
        )
    }
}

fn escape_toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_config_path(label: &str) -> PathBuf {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!(
                "webpshot_cfg_test_{}_{}_{}",
                std::process::id(),
                label,
                id
            ))
            .join("config.toml")
    }

    fn cleanup_parent(path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn default_effort_is_one_and_round_trips() {
        let cfg = Config::default();
        assert_eq!(cfg.webp_effort, 1);
        assert_eq!(cfg.final_webp_effort, 6);
        assert_eq!(cfg.lossy_quality, 90);
        assert!(cfg.preview_after_capture);

        let rendered = cfg.render_toml();
        let parsed: Config = toml::from_str(&rendered).expect("valid rendered toml");
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn missing_effort_defaults_to_one_while_explicit_values_preserved() {
        let path = temp_config_path("efforts");
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();

        // Missing field -> defaults to 1
        fs::write(&path, "lossy_quality = 85\n").unwrap();
        match Config::load_from(&path) {
            LoadOutcome::Loaded { config, .. } => {
                assert_eq!(config.webp_effort, 1);
                assert_eq!(config.lossy_quality, 85);
            }
            other => panic!("expected Loaded, got {other:?}"),
        }

        // Explicit 0, 1, 4, 6 preserved
        for effort in [0u8, 1, 4, 6] {
            fs::write(&path, format!("webp_effort = {effort}\n")).unwrap();
            match Config::load_from(&path) {
                LoadOutcome::Loaded { config, .. } => assert_eq!(config.webp_effort, effort),
                other => panic!("expected Loaded for effort {effort}, got {other:?}"),
            }
        }

        // Out-of-range clamping
        fs::write(&path, "webp_effort = 99\nlossy_quality = 0\n").unwrap();
        match Config::load_from(&path) {
            LoadOutcome::Loaded { config, .. } => {
                assert_eq!(config.webp_effort, 6);
                assert_eq!(config.lossy_quality, 1);
            }
            other => panic!("expected Loaded for clamped values, got {other:?}"),
        }

        // Save/reload round-trip with explicit effort 4
        let custom = Config {
            webp_effort: 4,
            lossy_quality: 82,
            auto_convert_clipboard: true,
            ..Config::default()
        };
        custom.save_to(&path).unwrap();
        match Config::reload_from(&path, None, true) {
            ReloadOutcome::Reloaded { config, .. } => assert_eq!(config, custom),
            other => panic!("expected Reloaded, got {other:?}"),
        }

        cleanup_parent(&path);
    }

    #[test]
    fn fresh_install_writes_default_effort_one() {
        let path = temp_config_path("fresh");
        match Config::load_from(&path) {
            LoadOutcome::Loaded { config, .. } => {
                assert_eq!(config.webp_effort, 1);
                assert!(path.exists());
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        cleanup_parent(&path);
    }

    #[test]
    fn invalid_toml_is_preserved_and_blocks_silent_overwrite() {
        let path = temp_config_path("invalid");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let broken = "hotkey = [not valid toml\n";
        fs::write(&path, broken).unwrap();

        // First launch with invalid file uses defaults in memory and leaves file untouched
        match Config::load_from(&path) {
            LoadOutcome::InvalidOnDisk { config, .. } => {
                assert_eq!(config, Config::default());
                assert_eq!(fs::read_to_string(&path).unwrap(), broken);
            }
            other => panic!("expected InvalidOnDisk, got {other:?}"),
        }

        // Forced reload reports error without crashing
        match Config::reload_from(&path, None, true) {
            ReloadOutcome::Failed { error, .. } => assert!(error.contains("Invalid TOML")),
            other => panic!("expected Failed, got {other:?}"),
        }

        // Tray toggle must not silently overwrite broken user file
        let toggled = Config {
            auto_convert_clipboard: true,
            ..Config::default()
        };
        assert!(toggled.save_to_preserving_invalid(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);

        // Once user fixes the file, reload succeeds
        fs::write(&path, "webp_effort = 3\n").unwrap();
        match Config::reload_from(&path, None, true) {
            ReloadOutcome::Reloaded { config, .. } => assert_eq!(config.webp_effort, 3),
            other => panic!("expected Reloaded after fix, got {other:?}"),
        }

        cleanup_parent(&path);
    }

    #[test]
    fn r11_propagates_save_failure_when_target_is_unwritable() {
        let dir_as_file = temp_config_path("unwritable_dir");
        fs::create_dir_all(&dir_as_file).unwrap();
        let cfg = Config::default();
        assert!(cfg.save_to(&dir_as_file).is_err());
        assert!(cfg.save_to_preserving_invalid(&dir_as_file).is_err());
        cleanup_parent(&dir_as_file);
    }

    #[test]
    fn escapes_control_characters_in_rendered_toml() {
        let cfg = Config {
            hotkey: "ctrl+alt+w\nwith\t\"quotes\"\\slash".to_string(),
            ..Config::default()
        };
        let rendered = cfg.render_toml();
        let parsed: Config = toml::from_str(&rendered).expect("escaped toml must remain valid");
        assert_eq!(parsed.hotkey, cfg.hotkey);
    }
}
