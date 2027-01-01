use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

fn default_back_hotkey() -> String {
    "Escape".to_string()
}

fn default_launch_on_startup() -> bool {
    false
}

/// How much detail captures keep. The bitrate setting only caps it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum VideoQuality {
    Compact,
    #[default]
    Standard,
    High,
    VeryHigh,
}

impl VideoQuality {
    /// NVENC constant-quality target: lower keeps more detail and uses more bits.
    pub fn cq(self) -> u8 {
        match self {
            Self::Compact => 28,
            Self::Standard => 24,
            Self::High => 20,
            Self::VeryHigh => 17,
        }
    }
}

/// What ends up in the picture of a clip.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CaptureSource {
    /// Only the window of the game being played.
    #[default]
    Game,
    /// One monitor, chosen by `capture_monitor`.
    Monitor,
    /// Every monitor side by side in the same clip.
    AllTogether,
    /// Every monitor in its own clip.
    AllSeparate,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    pub clip_folder: String,
    pub capture_source: CaptureSource,
    /// Windows device name of the monitor to record; `None` is the main one.
    pub capture_monitor: Option<String>,
    pub replay_buffer_secs: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_quality: VideoQuality,
    pub bitrate_kbps: u32,
    pub clip_hotkey: String,
    pub quick_edit_hotkey: String,
    pub manual_record_hotkey: String,
    #[serde(default = "default_back_hotkey")]
    pub back_hotkey: String,
    pub auto_open_editor: bool,
    pub capture_cursor: bool,
    pub mic_enabled: bool,
    pub mic_device_id: Option<String>,
    pub buffer_on_startup: bool,
    #[serde(default = "default_launch_on_startup")]
    pub launch_on_startup: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        let user_profile = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
        let default_folder = PathBuf::from(user_profile)
            .join("Videos")
            .join("QuickClipping")
            .to_string_lossy()
            .to_string();

        Self {
            clip_folder: default_folder,
            capture_source: CaptureSource::default(),
            capture_monitor: None,
            replay_buffer_secs: 150,
            width: 1920,
            height: 1080,
            fps: 60,
            video_quality: VideoQuality::default(),
            bitrate_kbps: 10_000,
            clip_hotkey: String::new(),
            quick_edit_hotkey: String::new(),
            manual_record_hotkey: String::new(),
            back_hotkey: default_back_hotkey(),
            auto_open_editor: false,
            capture_cursor: true,
            mic_enabled: true,
            mic_device_id: None,
            buffer_on_startup: true,
            launch_on_startup: false,
        }
    }
}

/// Syncs the per-user Windows Startup registry key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`)
/// so the app starts automatically at login minimized to the System Tray.
/// Skips registering temporary Cargo `target\debug\` dev binaries that require a live Vite server.
pub fn sync_windows_startup_entry(enabled: bool) {
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "QuickClipping";

    if enabled {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe_str = exe.to_string_lossy();
        let exe_str_lower = exe_str.to_ascii_lowercase();
        if exe_str_lower.contains(r"\target\debug\") || exe_str_lower.contains(r"\target\release\") {
            return;
        }
        let launch_cmd = format!("\"{exe_str}\" --minimized");
        let _ = crate::sys::hidden_command("reg.exe")
            .args([
                "ADD",
                RUN_KEY,
                "/v",
                VALUE_NAME,
                "/t",
                "REG_SZ",
                "/d",
                &launch_cmd,
                "/f",
            ])
            .status();
    } else {
        let _ = crate::sys::hidden_command("reg.exe")
            .args(["DELETE", RUN_KEY, "/v", VALUE_NAME, "/f"])
            .status();
    }
}

impl AppSettings {
    pub fn sanitized(mut self) -> Self {
        self.replay_buffer_secs = self.replay_buffer_secs.clamp(15, 900);
        self.fps = self.fps.clamp(15, 120);
        self.bitrate_kbps = self.bitrate_kbps.clamp(1_000, 100_000);
        if self.width < 320 || self.height < 240 {
            self.width = 1920;
            self.height = 1080;
        }
        if self.clip_folder.trim().is_empty() {
            self.clip_folder = Self::default().clip_folder;
        }
        // Ensure even dimensions for NV12 / H.264
        self.width = self.width.min(7680) & !1;
        self.height = self.height.min(4320) & !1;
        self
    }

    pub fn has_capture_bind(&self) -> bool {
        !self.clip_hotkey.trim().is_empty() || !self.manual_record_hotkey.trim().is_empty()
    }

    pub fn default_config_path() -> PathBuf {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join("QuickClipping").join("settings.json")
    }

    pub fn load_default() -> Self {
        let path = Self::default_config_path();
        Self::load_or_reset(&path)
    }

    /// Loads `path`, falling back to defaults. An unreadable file is kept as `.json.bad` so the
    /// next save does not destroy it.
    fn load_or_reset(path: &Path) -> Self {
        Self::load_from_path(path).unwrap_or_else(|e| {
            eprintln!("[QuickClipping] Could not load settings: {e}");
            if matches!(e, ConfigError::Json(_)) {
                let _ = fs::rename(path, path.with_extension("json.bad"));
            }
            Self::default()
        })
    }

    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let parsed: Self = serde_json::from_str(&raw)?;
        Ok(parsed.sanitized())
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let clean = self.clone().sanitized();
        let json = serde_json::to_string_pretty(&clean)?;
        let tmp = crate::sys::unique_temp_path(path, "settings", 1, "json");
        let mut guard = crate::sys::TempFileGuard::from_paths(vec![tmp.clone()]);
        // Flush to disk before the swap so a power loss cannot leave an empty settings file
        let mut file = fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut file, json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        crate::sys::replace_file_atomically(&tmp, path)?;
        guard.disarm();
        Ok(())
    }

    pub fn save_default(&self) -> Result<(), ConfigError> {
        self.save_to_path(&Self::default_config_path())
    }

    pub fn ensure_clip_folder(&self) -> Result<PathBuf, ConfigError> {
        let dir = PathBuf::from(&self.clip_folder);
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(dir.join(crate::sys::CACHE_DIR_NAME))?;
        Ok(dir)
    }
}

pub const MIN_WINDOW_WIDTH: u32 = 900;
pub const MIN_WINDOW_HEIGHT: u32 = 600;
pub const DEFAULT_WINDOW_WIDTH: u32 = 1240;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 780;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            maximized: false,
        }
    }
}

impl WindowState {
    pub fn sanitized(mut self) -> Self {
        self.width = self.width.clamp(MIN_WINDOW_WIDTH, 7680);
        self.height = self.height.clamp(MIN_WINDOW_HEIGHT, 4320);
        self
    }

    pub fn default_path() -> PathBuf {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join("QuickClipping").join("window_state.json")
    }

    pub fn load_default() -> Self {
        Self::load_from_path(&Self::default_path()).unwrap_or_default()
    }

    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let parsed: Self = serde_json::from_str(&raw)?;
        Ok(parsed.sanitized())
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let clean = self.sanitized();
        let json = serde_json::to_string_pretty(&clean)?;
        let tmp = crate::sys::unique_temp_path(path, "winstate", 1, "json");
        let mut guard = crate::sys::TempFileGuard::from_paths(vec![tmp.clone()]);
        fs::write(&tmp, json)?;
        crate::sys::replace_file_atomically(&tmp, path)?;
        guard.disarm();
        Ok(())
    }

    pub fn save_default(&self) -> Result<(), ConfigError> {
        self.save_to_path(&Self::default_path())
    }
}

/// Resolves a bundled sidecar binary (`ffmpeg` or `ffprobe`) in both dev/test and installed builds.
pub fn resolve_sidecar_binary(base_name: &str) -> PathBuf {
    let target_name = format!("{base_name}-x86_64-pc-windows-msvc.exe");
    let plain_name = format!("{base_name}.exe");

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [
                dir.join(&plain_name),
                dir.join(&target_name),
                dir.join("binaries").join(&target_name),
            ] {
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }

    // Dev / cargo test fallback relative to CARGO_MANIFEST_DIR (excluded from release builds
    // so the builder's local filesystem path is never embedded in distributed binaries).
    #[cfg(any(debug_assertions, test))]
    {
        let manifest_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join(&target_name);
        if manifest_bin.exists() {
            return manifest_bin;
        }
    }

    PathBuf::from(plain_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_settings_roundtrip_and_sanitization() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("settings.json");

        let mut s = AppSettings::default();
        s.replay_buffer_secs = 9_999; // should clamp to 15 minutes
        s.width = 1921; // odd -> 1920
        s.save_to_path(&cfg_path).unwrap();

        let loaded = AppSettings::load_from_path(&cfg_path).unwrap();
        assert_eq!(loaded.replay_buffer_secs, 900);
        assert_eq!(loaded.width, 1920);

        // Files written before the quality setting existed keep the quality they had
        let mut old_val = serde_json::to_value(&loaded).unwrap();
        old_val.as_object_mut().unwrap().remove("videoQuality");
        let old_path = dir.path().join("old_settings.json");
        fs::write(&old_path, old_val.to_string()).unwrap();
        let loaded_old = AppSettings::load_from_path(&old_path).unwrap();
        assert_eq!(loaded_old.video_quality.cq(), 24);
        assert_eq!(loaded_old.replay_buffer_secs, 900);

        // Legacy settings.json containing removed "isolatedAppExe" must still load cleanly
        let legacy_path = dir.path().join("legacy_settings.json");
        let mut legacy_val = serde_json::to_value(&loaded).unwrap();
        legacy_val
            .as_object_mut()
            .unwrap()
            .insert("isolatedAppExe".into(), serde_json::json!("Discord.exe"));
        fs::write(&legacy_path, serde_json::to_string_pretty(&legacy_val).unwrap()).unwrap();
        let loaded_legacy = AppSettings::load_from_path(&legacy_path).unwrap();
        assert_eq!(loaded_legacy.width, 1920);
    }

    #[test]
    fn test_broken_settings_file_is_kept_aside() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ broken").unwrap();
        assert_eq!(AppSettings::load_or_reset(&path), AppSettings::default());
        let kept = fs::read_to_string(dir.path().join("settings.json.bad")).unwrap();
        assert_eq!(kept, "{ broken");
    }

    #[test]
    fn test_window_state_roundtrip_and_clamping() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("window_state.json");

        // Tiny / zero dimensions clamp up to minimum window size
        let tiny = WindowState {
            width: 0,
            height: 120,
            maximized: true,
        };
        tiny.save_to_path(&state_path).unwrap();
        let loaded_tiny = WindowState::load_from_path(&state_path).unwrap();
        assert_eq!(loaded_tiny.width, MIN_WINDOW_WIDTH);
        assert_eq!(loaded_tiny.height, MIN_WINDOW_HEIGHT);
        assert!(loaded_tiny.maximized);

        // Normal resized dimensions persist accurately
        let custom = WindowState {
            width: 1680,
            height: 980,
            maximized: false,
        };
        custom.save_to_path(&state_path).unwrap();
        let loaded_custom = WindowState::load_from_path(&state_path).unwrap();
        assert_eq!(loaded_custom, custom);
    }

    #[test]
    fn test_resolve_ffmpeg_sidecar_exists_in_dev() {
        let ffmpeg = resolve_sidecar_binary("ffmpeg");
        let ffprobe = resolve_sidecar_binary("ffprobe");
        assert!(ffmpeg.exists(), "expected ffmpeg sidecar at {:?}", ffmpeg);
        assert!(ffprobe.exists(), "expected ffprobe sidecar at {:?}", ffprobe);
    }

    #[test]
    fn test_default_launch_on_startup_is_disabled() {
        assert!(!AppSettings::default().launch_on_startup);
        let dir = tempdir().unwrap();
        let path = dir.path().join("no_startup_field.json");
        let mut val = serde_json::to_value(AppSettings::default()).unwrap();
        val.as_object_mut().unwrap().remove("launchOnStartup");
        fs::write(&path, serde_json::to_string(&val).unwrap()).unwrap();
        let loaded = AppSettings::load_from_path(&path).unwrap();
        assert!(!loaded.launch_on_startup);
    }

    #[test]
    fn test_default_back_hotkey_is_escape() {
        assert_eq!(AppSettings::default().back_hotkey, "Escape");
        let dir = tempdir().unwrap();
        let path = dir.path().join("no_back_hotkey_field.json");
        let mut val = serde_json::to_value(AppSettings::default()).unwrap();
        val.as_object_mut().unwrap().remove("backHotkey");
        fs::write(&path, serde_json::to_string(&val).unwrap()).unwrap();
        let loaded = AppSettings::load_from_path(&path).unwrap();
        assert_eq!(loaded.back_hotkey, "Escape");
    }
}
