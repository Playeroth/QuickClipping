//! Central Windows process, sidecar, file, and window helpers shared across the backend.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use tauri::{AppHandle, Manager};

pub const CACHE_DIR_NAME: &str = ".quickclipping_cache";
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

static FFMPEG_PATH: OnceLock<PathBuf> = OnceLock::new();
static FFPROBE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Cached path to the bundled `ffmpeg` executable.
pub fn ffmpeg_exe() -> &'static Path {
    FFMPEG_PATH
        .get_or_init(|| crate::config::resolve_sidecar_binary("ffmpeg"))
        .as_path()
}

/// Cached path to the bundled `ffprobe` executable.
pub fn ffprobe_exe() -> &'static Path {
    FFPROBE_PATH
        .get_or_init(|| crate::config::resolve_sidecar_binary("ffprobe"))
        .as_path()
}

/// Builds a `Command` that never flashes a console window on Windows (`CREATE_NO_WINDOW`)
/// and runs at `BELOW_NORMAL_PRIORITY_CLASS` so background FFmpeg/FFprobe jobs never
/// preempt foreground games, with stdin/stdout/stderr defaulted to null.
pub fn hidden_command<S: AsRef<OsStr>>(program: S) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Builds a hidden `Command` at normal process priority for user-triggered clip muxing
/// so saving a clip is not starved while a heavy game is running.
pub fn hidden_command_normal_priority<S: AsRef<OsStr>>(program: S) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Strips Windows extended-length verbatim prefixes (`\\?\UNC\` -> `\\`, `\\?\` -> ``)
/// so File Explorer, `CF_HDROP` clipboard, and shell commands accept the path cleanly.
pub fn strip_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        raw.into_owned()
    }
}

/// Returns `true` if `path` exists on disk and has non-zero length.
pub fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

/// Returns `true` if `path` is a real clip file (`.mp4`/`.mkv`, not hidden/temp, >= 1 KB).
pub fn is_valid_clip_file(path: &Path) -> bool {
    let Some(meta) = fs::metadata(path).ok() else {
        return false;
    };
    if !meta.is_file() || meta.len() < 1024 {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') || name.contains(".tmp") {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    ext == "mp4" || ext == "mkv"
}

/// Generates a hidden sibling temporary file path next to `target` (same volume for atomic rename).
pub fn unique_temp_path(target: &Path, tag: &str, seq: u64, ext: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    parent.join(format!(".{stem}.{tag}_{seq}.tmp.{ext}"))
}

/// RAII guard that removes tracked temporary files on drop unless explicitly disarmed.
pub struct TempFileGuard {
    paths: Vec<PathBuf>,
    disarmed: bool,
}

impl TempFileGuard {
    pub fn new() -> Self {
        Self {
            paths: Vec::new(),
            disarmed: false,
        }
    }

    pub fn from_paths(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            disarmed: false,
        }
    }

    pub fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    pub fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Default for TempFileGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            for p in &self.paths {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// Atomically replaces `dst` with `src`, retrying briefly on Windows if another reader
/// (e.g., WebView2 `<video>` or Explorer thumbnailer) is releasing its file handle.
pub fn replace_file_atomically(src: &Path, dst: &Path) -> std::io::Result<()> {
    replace_file_atomically_cancellable(src, dst, 10, 40, None)
}

/// Atomically replaces `dst` with `src` with a configurable retry budget.
/// If `cancel` is provided, stops early when cancelled or if `dst` was deleted.
pub fn replace_file_atomically_cancellable(
    src: &Path,
    dst: &Path,
    max_attempts: usize,
    delay_ms: u64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    let mut last_err = None;
    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        if let Some(flag) = cancel {
            if flag.load(std::sync::atomic::Ordering::Acquire) || !dst.exists() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "replace cancelled",
                ));
            }
        }
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < attempts {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// Unminimizes, shows, and focuses the main application window.
pub fn focus_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}
