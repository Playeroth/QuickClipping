use crate::sys::{
    hidden_command, is_non_empty_file, is_valid_clip_file, strip_verbatim_prefix, CACHE_DIR_NAME,
};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;
use thiserror::Error;

static CACHE_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_cache_temp_path(cache_dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let seq = CACHE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    cache_dir.join(format!("{stem}.{pid}.{nanos}.{seq}.tmp.{ext}"))
}

fn preview_audio_cache_path(cache_dir: &Path, clip_id: &str, track_idx: usize) -> PathBuf {
    cache_dir.join(format!("{clip_id}_track_{track_idx}_v2.m4a"))
}

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("FFprobe failed: {0}")]
    ProbeFailed(String),
    #[error("FFmpeg failed: {0}")]
    FfmpegFailed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackInfo {
    pub track_index: usize,
    pub label: String,
    pub preview_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipInfo {
    pub id: String,
    pub path: String,
    pub file_name: String,
    pub created_ms: u64,
    pub size_bytes: u64,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub thumbnail_path: Option<String>,
    pub audio_tracks: Vec<AudioTrackInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ProbeCacheEntry {
    size_bytes: u64,
    modified_ms: u64,
    duration_secs: f64,
    width: u32,
    height: u32,
    fps: f64,
    audio_track_labels: Vec<String>,
}

pub fn clip_cache_key(path: &Path, size_bytes: u64, modified_ms: u64) -> String {
    let mut h = DefaultHasher::new();
    path.to_string_lossy().to_ascii_lowercase().hash(&mut h);
    size_bytes.hash(&mut h);
    modified_ms.hash(&mut h);
    format!("{:016x}", h.finish())
}

pub fn cache_dir_for_clips(clip_folder: &Path) -> PathBuf {
    clip_folder.join(CACHE_DIR_NAME)
}

/// Scans `clip_folder` for `.mp4`/`.mkv` clips, sorted newest-first, ignoring temp files & cache dir.
pub fn scan_clip_folder(
    clip_folder: &Path,
    ffprobe_exe: &Path,
    ffmpeg_exe: &Path,
) -> Result<Vec<ClipInfo>, LibraryError> {
    if !clip_folder.exists() {
        fs::create_dir_all(clip_folder)?;
    }
    let cache_dir = cache_dir_for_clips(clip_folder);
    fs::create_dir_all(&cache_dir)?;

    let mut entries: Vec<(PathBuf, u64, u64)> = Vec::new();
    for entry in fs::read_dir(clip_folder)?.flatten() {
        let path = entry.path();
        if !is_valid_clip_file(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        entries.push((path, meta.len(), modified_ms));
    }

    // Newest first
    entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let mut clips = Vec::with_capacity(entries.len());
    for (path, size_bytes, modified_ms) in entries {
        let key = clip_cache_key(&path, size_bytes, modified_ms);
        let probe = load_or_probe(&path, size_bytes, modified_ms, &key, &cache_dir, ffprobe_exe);
        let thumb_path = ensure_thumbnail(&path, &key, &cache_dir, ffmpeg_exe, probe.duration_secs);

        let audio_tracks = probe
            .audio_track_labels
            .iter()
            .enumerate()
            .map(|(idx, label)| {
                let m4a = preview_audio_cache_path(&cache_dir, &key, idx);
                AudioTrackInfo {
                    track_index: idx,
                    label: label.clone(),
                    preview_path: is_non_empty_file(&m4a)
                        .then(|| m4a.to_string_lossy().to_string()),
                }
            })
            .collect();

        clips.push(ClipInfo {
            id: key,
            file_name: path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            path: path.to_string_lossy().to_string(),
            created_ms: modified_ms,
            size_bytes,
            duration_secs: probe.duration_secs,
            width: probe.width,
            height: probe.height,
            fps: probe.fps,
            thumbnail_path: thumb_path.map(|p| p.to_string_lossy().to_string()),
            audio_tracks,
        });
    }

    Ok(clips)
}

fn load_or_probe(
    path: &Path,
    size_bytes: u64,
    modified_ms: u64,
    key: &str,
    cache_dir: &Path,
    ffprobe_exe: &Path,
) -> ProbeCacheEntry {
    let cache_file = cache_dir.join(format!("{key}.probe.json"));
    if let Ok(raw) = fs::read_to_string(&cache_file) {
        if let Ok(cached) = serde_json::from_str::<ProbeCacheEntry>(&raw) {
            if cached.size_bytes == size_bytes && cached.modified_ms == modified_ms {
                return cached;
            }
        }
    }

    let probed = probe_clip_metadata(path, size_bytes, modified_ms, ffprobe_exe).unwrap_or(
        ProbeCacheEntry {
            size_bytes,
            modified_ms,
            duration_secs: 0.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            audio_track_labels: vec!["Game/System".into()],
        },
    );

    if let Ok(json) = serde_json::to_string(&probed) {
        let _ = fs::write(&cache_file, json);
    }
    probed
}

fn probe_clip_metadata(
    path: &Path,
    size_bytes: u64,
    modified_ms: u64,
    ffprobe_exe: &Path,
) -> Result<ProbeCacheEntry, LibraryError> {
    let output = hidden_command(ffprobe_exe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;

    if !output.status.success() {
        return Err(LibraryError::ProbeFailed(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }

    let v: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| LibraryError::ProbeFailed(e.to_string()))?;

    let duration_secs = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut width = 1920u32;
    let mut height = 1080u32;
    let mut fps = 60.0f64;
    let mut audio_labels: Vec<String> = Vec::new();
    let default_names = ["Game / System", "Microphone", "App Audio"];

    if let Some(streams) = v["streams"].as_array() {
        for s in streams {
            match s["codec_type"].as_str() {
                Some("video") => {
                    width = s["width"].as_u64().unwrap_or(1920) as u32;
                    height = s["height"].as_u64().unwrap_or(1080) as u32;
                    if let Some(rate) = s["avg_frame_rate"].as_str() {
                        if let Some((n, d)) = rate.split_once('/') {
                            if let (Ok(nv), Ok(dv)) = (n.parse::<f64>(), d.parse::<f64>()) {
                                if dv > 0.0 && nv > 0.0 {
                                    fps = (nv / dv).clamp(15.0, 120.0);
                                }
                            }
                        }
                    }
                }
                Some("audio") => {
                    let idx = audio_labels.len();
                    let title = s["tags"]["title"]
                        .as_str()
                        .or_else(|| s["tags"]["handler_name"].as_str())
                        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("SoundHandler"))
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| {
                            default_names
                                .get(idx)
                                .copied()
                                .unwrap_or("Audio Track")
                                .to_string()
                        });
                    audio_labels.push(title);
                }
                _ => {}
            }
        }
    }

    Ok(ProbeCacheEntry {
        size_bytes,
        modified_ms,
        duration_secs,
        width,
        height,
        fps,
        audio_track_labels: audio_labels,
    })
}

fn ensure_thumbnail(
    clip_path: &Path,
    key: &str,
    cache_dir: &Path,
    ffmpeg_exe: &Path,
    duration_secs: f64,
) -> Option<PathBuf> {
    let thumb = cache_dir.join(format!("{key}_hd.jpg"));
    if is_non_empty_file(&thumb) {
        return Some(thumb);
    }
    let tmp_thumb = unique_cache_temp_path(cache_dir, &format!("{key}_hd"), "jpg");
    let seek = (duration_secs * 0.25).clamp(0.0, 5.0);
    let ok = hidden_command(ffmpeg_exe)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{seek:.2}"),
            "-i",
        ])
        .arg(clip_path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(1280,iw)':-2:flags=lanczos",
            "-q:v",
            "2",
        ])
        .arg(&tmp_thumb)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok && is_non_empty_file(&tmp_thumb) {
        if fs::rename(&tmp_thumb, &thumb).is_err() {
            let _ = fs::remove_file(&tmp_thumb);
        }
        is_non_empty_file(&thumb).then_some(thumb)
    } else {
        let _ = fs::remove_file(&tmp_thumb);
        is_non_empty_file(&thumb).then_some(thumb)
    }
}

/// Generates (or returns cached) a single horizontal JPEG filmstrip sprite sheet of `frame_count`
/// evenly spaced frames for the Quick Editor timeline. Uses `-skip_frame nokey` on longer clips
/// so 150-second clips build in ~150ms.
pub fn ensure_timeline_filmstrip(
    clip_path: &Path,
    clip_id: &str,
    cache_dir: &Path,
    ffmpeg_exe: &Path,
    duration_secs: f64,
    frame_count: u32,
) -> Result<PathBuf, LibraryError> {
    fs::create_dir_all(cache_dir)?;
    let count = frame_count.clamp(6, 30);
    let safe_id: String = clip_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let strip_path = cache_dir.join(format!("{safe_id}_strip_{count}.jpg"));
    if is_non_empty_file(&strip_path) {
        return Ok(strip_path);
    }

    let dur = duration_secs.max(0.5);
    let fps = (count as f64) / dur;
    let tmp_path = unique_cache_temp_path(cache_dir, &format!("{safe_id}_strip_{count}"), "jpg");
    let vf = format!(
        "fps={fps:.5},scale=160:90:force_original_aspect_ratio=increase,crop=160:90,tile={count}x1"
    );

    let mut cmd = hidden_command(ffmpeg_exe);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
    // Keyframe-only decode makes >=8s clips 10-20x faster (~80-150ms)
    if dur >= 8.0 {
        cmd.args(["-skip_frame", "nokey"]);
    }
    let output = cmd
        .arg("-i")
        .arg(clip_path)
        .args(["-an", "-sn", "-dn", "-frames:v", "1", "-vf", &vf, "-q:v", "5"])
        .arg(&tmp_path)
        .stderr(Stdio::piped())
        .output()?;

    if !output.status.success() || !tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
        return Err(LibraryError::ProbeFailed(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }

    if fs::rename(&tmp_path, &strip_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    Ok(strip_path)
}

/// Pre-warms probe metadata, thumbnail, 20-frame timeline filmstrip, and demuxed `.m4a`
/// preview tracks in the background right after a clip is created so Quick Editor opens instantly.
pub fn prewarm_clip_cache(
    clip_path: &Path,
    clip_folder: &Path,
    ffprobe_exe: &Path,
    ffmpeg_exe: &Path,
) {
    let Ok(meta) = fs::metadata(clip_path) else {
        return;
    };
    let size_bytes = meta.len();
    if size_bytes < 1024 {
        return;
    }
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let cache_dir = cache_dir_for_clips(clip_folder);
    let _ = fs::create_dir_all(&cache_dir);
    let key = clip_cache_key(clip_path, size_bytes, modified_ms);

    let probe = load_or_probe(clip_path, size_bytes, modified_ms, &key, &cache_dir, ffprobe_exe);
    let _ = ensure_thumbnail(clip_path, &key, &cache_dir, ffmpeg_exe, probe.duration_secs);
    let _ = ensure_timeline_filmstrip(
        clip_path,
        &key,
        &cache_dir,
        ffmpeg_exe,
        probe.duration_secs,
        20,
    );
    if !probe.audio_track_labels.is_empty() {
        let _ = ensure_preview_audio_tracks(
            clip_path,
            &key,
            &cache_dir,
            ffmpeg_exe,
            probe.audio_track_labels.len(),
        );
    }
}

/// Demuxes each audio track via zero-reencode stream copy (`-c:a copy`) to `.m4a` (<50ms)
/// so WebView2 `<audio>` elements can independently mute and adjust volume in Quick Editor.
pub fn ensure_preview_audio_tracks(
    clip_path: &Path,
    clip_id: &str,
    cache_dir: &Path,
    ffmpeg_exe: &Path,
    track_count: usize,
) -> Result<Vec<String>, LibraryError> {
    fs::create_dir_all(cache_dir)?;
    let mut paths = Vec::with_capacity(track_count);
    let mut missing_indices = Vec::new();

    for i in 0..track_count {
        let out = preview_audio_cache_path(cache_dir, clip_id, i);
        if !is_non_empty_file(&out) {
            let tmp = unique_cache_temp_path(cache_dir, &format!("{clip_id}_track_{i}_v2"), "m4a");
            missing_indices.push((i, tmp, out.clone()));
        }
        paths.push(out.to_string_lossy().to_string());
    }

    if missing_indices.is_empty() {
        return Ok(paths);
    }

    // Single FFmpeg invocation demuxes all missing tracks into unique temp files,
    // then atomically renames them so concurrent callers (React StrictMode / prewarm)
    // never write to the same `.m4a` simultaneously and corrupt the AAC stream.
    let mut cmd = hidden_command(ffmpeg_exe);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(clip_path);

    for (idx, tmp, _) in &missing_indices {
        cmd.args([
            "-map",
            &format!("0:a:{idx}"),
            "-vn",
            "-c:a",
            "copy",
            "-movflags",
            "+faststart",
        ])
        .arg(tmp);
    }

    let output = cmd.stderr(Stdio::piped()).output()?;

    if !output.status.success() {
        for (_, tmp, _) in &missing_indices {
            let _ = fs::remove_file(tmp);
        }
        return Err(LibraryError::FfmpegFailed(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }

    for (_, tmp, out) in &missing_indices {
        if is_non_empty_file(tmp) {
            if fs::rename(tmp, out).is_err() {
                let _ = fs::remove_file(tmp);
            }
        } else {
            let _ = fs::remove_file(tmp);
        }
    }

    Ok(paths)
}

pub fn delete_clip(clip_path: &Path) -> Result<(), LibraryError> {
    if !clip_path.exists() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        move_to_recycle_bin_win32(clip_path)?;
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(clip_path)?;
        Ok(())
    }
}

#[cfg(windows)]
fn encode_double_null_wide(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s)
        .encode_wide()
        .chain([0u16, 0u16])
        .collect()
}

/// Moves a file to the Windows Recycle Bin silently via `SHFileOperationW`.
#[cfg(windows)]
fn move_to_recycle_bin_win32(path: &Path) -> Result<(), LibraryError> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
        SHFILEOPSTRUCTW,
    };

    let normalized = normalize_windows_shell_path(path);
    let wide = encode_double_null_wide(&normalized);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT).0 as u16,
        ..Default::default()
    };

    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 {
        return Err(LibraryError::Io(std::io::Error::other(format!(
            "failed to move clip to Recycle Bin (shell error {rc})"
        ))));
    }
    if op.fAnyOperationsAborted.as_bool() {
        return Err(LibraryError::Io(std::io::Error::other(
            "moving clip to Recycle Bin was aborted",
        )));
    }
    Ok(())
}

/// Atomically replaces `target_path` with `tmp_path`, retrying briefly on Windows
/// in case a preview range-read handle is still closing.
pub fn replace_file_atomically(tmp_path: &Path, target_path: &Path) -> Result<(), LibraryError> {
    if let Err(e) = crate::sys::replace_file_atomically(tmp_path, target_path) {
        let _ = fs::remove_file(tmp_path);
        return Err(LibraryError::Io(e));
    }
    Ok(())
}

#[cfg(windows)]
fn normalize_windows_shell_path(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(&resolved).replace('/', "\\")
}

#[cfg(windows)]
fn open_folder_and_select_win32(normalized_path: &str) -> Result<(), windows::core::Error> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};

    let wide: Vec<u16> = OsStr::new(normalized_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let select_item = |wide: &[u16]| -> Result<(), windows::core::Error> {
        unsafe {
            let mut pidl = std::ptr::null_mut();
            let result = SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None)
                .and_then(|_| SHOpenFolderAndSelectItems(pidl, None, 0));
            if !pidl.is_null() {
                CoTaskMemFree(Some(pidl as *const _));
            }
            result
        }
    };

    // SHOpenFolderAndSelectItems requires STA; if the calling thread is MTA, run on a dedicated STA thread.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if hr == RPC_E_CHANGED_MODE {
        std::thread::spawn(move || {
            let sta_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if sta_hr.is_err() {
                return Err(windows::core::Error::from(sta_hr));
            }
            let res = select_item(&wide);
            unsafe { CoUninitialize() };
            res
        })
        .join()
        .unwrap_or_else(|_| Err(windows::core::Error::from_win32()))
    } else if hr.is_ok() {
        let res = select_item(&wide);
        unsafe { CoUninitialize() };
        res
    } else {
        Err(windows::core::Error::from(hr))
    }
}

pub fn reveal_in_explorer(path: &Path) -> Result<(), LibraryError> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let normalized = normalize_windows_shell_path(path);
        if open_folder_and_select_win32(&normalized).is_err() {
            Command::new("explorer.exe")
                .raw_arg(format!("/select,\"{}\"", normalized))
                .spawn()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resolve_sidecar_binary;
    use tempfile::tempdir;

    #[test]
    fn test_scan_clip_folder_sorts_newest_first_and_ignores_temp_files() {
        let dir = tempdir().unwrap();
        let ffmpeg = resolve_sidecar_binary("ffmpeg");
        let ffprobe = resolve_sidecar_binary("ffprobe");

        let clip_a = dir.path().join("clip_old.mp4");
        let clip_b = dir.path().join("clip_new.mp4");
        let temp_file = dir.path().join("recording.mp4.tmp");

        // Write dummy >1KB files (probe will fall back cleanly on dummy bytes; we're testing sort & filter)
        fs::write(&clip_a, vec![0u8; 2048]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(&clip_b, vec![0u8; 2048]).unwrap();
        fs::write(&temp_file, vec![0u8; 2048]).unwrap();

        let clips = scan_clip_folder(dir.path(), &ffprobe, &ffmpeg).unwrap();
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0].file_name, "clip_new.mp4");
        assert_eq!(clips[1].file_name, "clip_old.mp4");
    }

    #[cfg(windows)]
    #[test]
    fn test_normalize_windows_shell_path_strips_verbatim_prefix() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("my clip (1).mp4");
        fs::write(&file, b"ok").unwrap();

        let normalized = normalize_windows_shell_path(&file);
        assert!(!normalized.starts_with(r"\\?\"));
        assert!(!normalized.contains('/'));
        assert!(normalized.ends_with("my clip (1).mp4"));
    }

    #[test]
    fn test_unique_cache_temp_path_is_distinct_across_calls() {
        let dir = tempdir().unwrap();
        let a = unique_cache_temp_path(dir.path(), "clip_track_0_v2", "m4a");
        let b = unique_cache_temp_path(dir.path(), "clip_track_0_v2", "m4a");
        assert_ne!(a, b);
        assert_eq!(a.extension().and_then(|e| e.to_str()), Some("m4a"));
        assert_eq!(b.extension().and_then(|e| e.to_str()), Some("m4a"));
    }

    #[cfg(windows)]
    #[test]
    fn test_encode_double_null_wide_terminates_with_two_nulls() {
        let wide = encode_double_null_wide(r"C:\Clips\clip.mp4");
        assert!(wide.len() >= 2);
        assert_eq!(&wide[wide.len() - 2..], &[0u16, 0u16]);
        assert!(!wide[..wide.len() - 2].contains(&0u16));
    }

    #[test]
    fn test_delete_clip_nonexistent_is_ok() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does_not_exist.mp4");
        assert!(delete_clip(&missing).is_ok());
    }
}
