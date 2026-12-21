use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const APP_NAME: &str = "WebPShot";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hotkey: String,
    pub clipboard_hotkey: String,
    pub lossy_quality: u8,
    pub webp_effort: u8,
    pub auto_convert_clipboard: bool,
    pub notifications: bool,
    pub notification_sound: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "ctrl+alt+w".to_string(),
            clipboard_hotkey: "ctrl+alt+v".to_string(),
            lossy_quality: 90,
            webp_effort: 4,
            auto_convert_clipboard: false,
            notifications: true,
            notification_sound: false,
        }
    }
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
    pub fn load() -> (Self, Option<SystemTime>) {
        let path = Self::config_path();
        if path.exists() {
            let mtime = file_mtime(&path);
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(mut cfg) = toml::from_str::<Config>(&raw) {
                    cfg.clamp();
                    return (cfg, mtime);
                }
            }
            return (Self::default(), mtime);
        }

        let cfg = Self::default();
        let _ = cfg.save();
        let mtime = file_mtime(&path);
        (cfg, mtime)
    }

    /// Reload config if `config.toml` has been modified on disk since `last_mtime`.
    pub fn reload_if_changed(last_mtime: &mut Option<SystemTime>) -> Option<Self> {
        let path = Self::config_path();
        let current_mtime = file_mtime(&path);
        if current_mtime.is_some() && current_mtime != *last_mtime {
            *last_mtime = current_mtime;
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(mut cfg) = toml::from_str::<Config>(&raw) {
                    cfg.clamp();
                    return Some(cfg);
                }
            }
        }
        None
    }

    /// Persist config with clear inline comments so editing in Notepad is effortless.
    pub fn save(&self) -> std::io::Result<Option<SystemTime>> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = self.render_toml();
        fs::write(&path, content)?;
        Ok(file_mtime(&path))
    }

    fn clamp(&mut self) {
        self.lossy_quality = self.lossy_quality.clamp(1, 100);
        self.webp_effort = self.webp_effort.clamp(0, 6);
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
# Both lossless and lossy are encoded in parallel and whichever is smaller is kept.
lossy_quality = {lossy_quality}
webp_effort = {webp_effort}

# Automatically convert any image placed on the clipboard (e.g. from Win+Shift+S) into WebP
auto_convert_clipboard = {auto_convert}

# Show Windows toast notifications after capture/conversion
notifications = {notifications}
notification_sound = {sound}
"#,
            lossy_quality = self.lossy_quality,
            webp_effort = self.webp_effort,
            auto_convert = self.auto_convert_clipboard,
            notifications = self.notifications,
            sound = self.notification_sound,
        )
    }
}

fn escape_toml_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_rendered_toml() {
        let cfg = Config::default();
        let rendered = cfg.render_toml();
        let parsed: Config = toml::from_str(&rendered).expect("valid rendered toml");
        assert_eq!(parsed.hotkey, cfg.hotkey);
        assert_eq!(parsed.clipboard_hotkey, cfg.clipboard_hotkey);
        assert_eq!(parsed.lossy_quality, cfg.lossy_quality);
        assert_eq!(parsed.webp_effort, cfg.webp_effort);
        assert_eq!(parsed.auto_convert_clipboard, cfg.auto_convert_clipboard);
        assert_eq!(parsed.notifications, cfg.notifications);
        assert_eq!(parsed.notification_sound, cfg.notification_sound);
    }
}
