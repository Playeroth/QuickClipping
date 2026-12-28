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

static TEMP_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Builds a `Command` that never flashes a console window on Windows (`CREATE_NO_WINDOW`)
/// and optionally lowers priority to `BELOW_NORMAL_PRIORITY_CLASS` so background FFmpeg/FFprobe
/// jobs never preempt foreground games, with stdin/stdout/stderr defaulted to null.
pub fn hidden_command_with_priority<S: AsRef<OsStr>>(program: S, normal_priority: bool) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    let flags = if normal_priority {
        CREATE_NO_WINDOW
    } else {
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    };
    cmd.creation_flags(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Builds a `Command` that never flashes a console window on Windows (`CREATE_NO_WINDOW`)
/// and runs at `BELOW_NORMAL_PRIORITY_CLASS` so background FFmpeg/FFprobe jobs never
/// preempt foreground games, with stdin/stdout/stderr defaulted to null.
pub fn hidden_command<S: AsRef<OsStr>>(program: S) -> Command {
    hidden_command_with_priority(program, false)
}

/// Builds a hidden `Command` at normal process priority for user-triggered clip muxing
/// so saving a clip is not starved while a heavy game is running.
pub fn hidden_command_normal_priority<S: AsRef<OsStr>>(program: S) -> Command {
    hidden_command_with_priority(program, true)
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

/// Normalizes a filesystem path into a case-folded comparison key (Unicode-aware).
pub fn normalize_path_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(&resolved)
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// Validates that `clip_id` contains only safe identifier characters (`[A-Za-z0-9_-]`)
/// and cannot traverse directories when interpolated into cache filenames.
pub fn sanitize_clip_id(clip_id: &str) -> Option<&str> {
    if clip_id.is_empty() || clip_id.len() > 160 {
        return None;
    }
    if clip_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(clip_id)
    } else {
        None
    }
}

/// Verifies that `path` resolves inside one of `allowed_roots` (canonicalized) and, when
/// `require_file` is true, refers to an existing regular file.
pub fn validate_path_in_roots(
    path: &Path,
    allowed_roots: &[PathBuf],
    require_file: bool,
) -> std::io::Result<PathBuf> {
    let resolved = if require_file {
        let canon = fs::canonicalize(path)?;
        if !canon.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Path is not a regular file",
            ));
        }
        canon
    } else if path.exists() {
        let canon = fs::canonicalize(path)?;
        if !canon.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Target path is not a regular file",
            ));
        }
        canon
    } else {
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Missing parent directory")
        })?;
        let file_name = path.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Missing file name")
        })?;
        if file_name == "." || file_name == ".." {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid target file name",
            ));
        }
        let canon_parent = fs::canonicalize(parent)?;
        canon_parent.join(file_name)
    };

    let target_key = normalize_path_key(&resolved);
    let inside = allowed_roots.iter().any(|root| {
        let root_key = normalize_path_key(root);
        if root_key.is_empty() {
            return false;
        }
        target_key == root_key
            || target_key
                .strip_prefix(&root_key)
                .is_some_and(|rest| rest.starts_with('\\'))
    });
    if !inside {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Path is outside the allowed clip folder",
        ));
    }
    Ok(resolved)
}

/// Returns `true` if `dir` has at least `required_bytes` free for the current user.
/// Returns `true` on query failure so callers remain non-blocking on unusual filesystems.
pub fn has_free_disk_space(dir: &Path, required_bytes: u64) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide.as_ptr()),
                Some(&mut free_avail),
                None,
                None,
            )
            .is_ok()
        };
        if ok {
            return free_avail >= required_bytes;
        }
    }
    #[cfg(not(windows))]
    let _ = (dir, required_bytes);
    true
}

/// Checks only the filename/extension of a candidate clip (no filesystem syscall).
pub fn is_valid_clip_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower.starts_with('.')
        || lower.ends_with(".tmp")
        || lower.ends_with(".tmp.mp4")
        || lower.ends_with(".tmp.mkv")
    {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    ext == "mp4" || ext == "mkv"
}

/// Returns `true` if `path` is a real clip file (`.mp4`/`.mkv`, not hidden/temp, >= 1 KB).
pub fn is_valid_clip_file(path: &Path) -> bool {
    if !is_valid_clip_filename(path) {
        return false;
    }
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() >= 1024)
        .unwrap_or(false)
}

/// Generates a collision-resistant hidden temporary file path inside `dir`.
pub fn unique_temp_path_in_dir(dir: &Path, stem: &str, tag: &str, seq: u64, ext: &str) -> PathBuf {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let unique = TEMP_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dir.join(format!(".{stem}.{tag}_{pid}_{nanos}_{seq}_{unique}.tmp.{ext}"))
}

/// Generates a hidden sibling temporary file path next to `target` (same volume for atomic rename).
pub fn unique_temp_path(target: &Path, tag: &str, seq: u64, ext: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    unique_temp_path_in_dir(parent, stem, tag, seq, ext)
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

fn is_retryable_replace_error(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
        matches!(err.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        err.kind() == std::io::ErrorKind::PermissionDenied
    }
}

/// Atomically replaces `dst` with `src` with a configurable retry budget.
/// Retries only on transient sharing/lock errors. If `cancel` is provided, stops early when
/// cancelled or if `dst` was deleted.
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
                if !is_retryable_replace_error(&e) {
                    return Err(e);
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_clip_id_blocks_traversal() {
        assert_eq!(sanitize_clip_id("abc123_def-456"), Some("abc123_def-456"));
        assert_eq!(sanitize_clip_id(""), None);
        assert_eq!(sanitize_clip_id("../secret"), None);
        assert_eq!(sanitize_clip_id("a\\b"), None);
        assert_eq!(sanitize_clip_id("a/b"), None);
        assert_eq!(sanitize_clip_id("clip.mp4"), None);
    }

    #[test]
    fn test_is_valid_clip_filename_allows_legit_tmp_substring() {
        assert!(is_valid_clip_filename(Path::new("my.tmp.clip.mp4")));
        assert!(!is_valid_clip_filename(Path::new(".hidden.mp4")));
        assert!(!is_valid_clip_filename(Path::new("clip.edit_1.tmp.mp4")));
        assert!(!is_valid_clip_filename(Path::new("clip.fmp4.tmp")));
    }

    #[test]
    fn test_validate_path_in_roots_enforces_root_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("clips");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let inside_file = root.join("ok.mp4");
        let outside_file = outside.join("bad.mp4");
        fs::write(&inside_file, b"ok").unwrap();
        fs::write(&outside_file, b"bad").unwrap();

        assert!(validate_path_in_roots(&inside_file, &[root.clone()], true).is_ok());
        assert!(validate_path_in_roots(&outside_file, &[root.clone()], true).is_err());
        assert!(validate_path_in_roots(&root, &[root.clone()], true).is_err());
    }
}
