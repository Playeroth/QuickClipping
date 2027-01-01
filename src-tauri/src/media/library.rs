use crate::sys::{hidden_command, is_non_empty_file, strip_verbatim_prefix, CACHE_DIR_NAME};
use std::collections::hash_map::DefaultHasher;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

const STALE_TMP_GRACE: Duration = Duration::from_secs(5 * 60);
const STALE_CLIP_CACHE_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

static CACHE_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);
static ARTIFACT_FLIGHT: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

/// Serializes concurrent cache-generation calls sharing `key` so duplicate FFmpeg processes
/// never race on the same thumbnail, filmstrip, or audio preview tracks.
fn with_artifact_flight<R>(key: &str, f: impl FnOnce() -> R) -> R {
    let map_mutex = ARTIFACT_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    let entry_arc = {
        let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    };

    struct CleanupGuard<'a> {
        map_mutex: &'a Mutex<HashMap<String, Arc<Mutex<()>>>>,
        key: &'a str,
        entry_arc: Arc<Mutex<()>>,
    }
    impl Drop for CleanupGuard<'_> {
        fn drop(&mut self) {
            let mut map = self.map_mutex.lock().unwrap_or_else(|e| e.into_inner());
            if map
                .get(self.key)
                .is_some_and(|e| Arc::ptr_eq(e, &self.entry_arc))
                && Arc::strong_count(&self.entry_arc) == 2
            {
                map.remove(self.key);
            }
        }
    }

    let cleanup = CleanupGuard {
        map_mutex,
        key,
        entry_arc,
    };
    let _guard = cleanup.entry_arc.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

fn extract_cache_artifact_clip_id(file_name: &str) -> Option<&str> {
    if file_name.len() < 17 {
        return None;
    }
    let id = &file_name[..16];
    if !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rest = &file_name[16..];
    if rest == ".probe.json"
        || rest == "_hd.jpg"
        || rest.starts_with("_strip_")
        || rest.starts_with("_track_")
    {
        Some(id)
    } else {
        None
    }
}

/// Removes stale temp files (>5 min) and orphaned clip artifacts (>24 h) from `.quickclipping_cache`.
/// Preserves active clip IDs, unrecognized files, directories, and future-timestamped files.
pub fn prune_stale_cache(
    cache_dir: &Path,
    active_clip_ids: &HashSet<String>,
    now: SystemTime,
) -> usize {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let age = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .unwrap_or(Duration::ZERO);
        let lower = name.to_ascii_lowercase();
        let is_tmp = lower.starts_with('.') && (lower.contains(".tmp.") || lower.ends_with(".tmp"));
        let should_delete = if is_tmp {
            age > STALE_TMP_GRACE
        } else if let Some(id) = extract_cache_artifact_clip_id(&lower) {
            !active_clip_ids.contains(id) && age > STALE_CLIP_CACHE_GRACE
        } else {
            false
        };
        if should_delete && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Removes pasted exports older than a day from the share folder.
pub fn remove_old_shares(clip_folder: &Path, now: SystemTime) -> usize {
    let Ok(entries) = fs::read_dir(share_dir_for_clips(clip_folder)) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let path = entry.path();
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mkv"))
                && entry
                    .metadata()
                    .ok()
                    .filter(|m| m.is_file())
                    .and_then(|m| m.modified().ok())
                    .and_then(|m| now.duration_since(m).ok())
                    .is_some_and(|age| age > STALE_CLIP_CACHE_GRACE)
        })
        .filter(|entry| fs::remove_file(entry.path()).is_ok())
        .count()
}

/// Removes export leftovers (>1 h) that a crash or forced shutdown left hidden in the clip folder.
/// Raw manual recordings (`.Rec_*.h264.tmp`) are kept because they can still be recovered.
pub fn remove_stale_clip_temps(clip_folder: &Path, now: SystemTime) -> usize {
    const TAGS: [&str; 6] = [".prebake_", ".edit_", ".export_", ".mux_", ".remux_", ".raw_"];
    let Ok(entries) = fs::read_dir(clip_folder) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            name.starts_with('.')
                && (name.ends_with(".tmp.mp4") || name.ends_with(".tmp.mkv"))
                && TAGS.iter().any(|t| name.contains(t))
                && entry
                    .metadata()
                    .ok()
                    .filter(|m| m.is_file())
                    .and_then(|m| m.modified().ok())
                    .and_then(|m| now.duration_since(m).ok())
                    .is_some_and(|age| age > Duration::from_secs(3600))
        })
        .filter(|entry| fs::remove_file(entry.path()).is_ok())
        .count()
}

fn unique_cache_temp_path(cache_dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let seq = CACHE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    crate::sys::unique_temp_path_in_dir(cache_dir, stem, "cache", seq, ext)
}

fn preview_audio_cache_path(cache_dir: &Path, clip_id: &str, track_idx: usize) -> PathBuf {
    let safe = crate::sys::sanitize_clip_id(clip_id).unwrap_or("invalid");
    cache_dir.join(format!("{safe}_track_{track_idx}_v2.m4a"))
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
    strip_verbatim_prefix(path).to_ascii_lowercase().hash(&mut h);
    size_bytes.hash(&mut h);
    modified_ms.hash(&mut h);
    format!("{:016x}", h.finish())
}

pub fn cache_dir_for_clips(clip_folder: &Path) -> PathBuf {
    clip_folder.join(CACHE_DIR_NAME)
}

/// Exports made for pasting. They only need to live until they are uploaded.
pub fn share_dir_for_clips(clip_folder: &Path) -> PathBuf {
    cache_dir_for_clips(clip_folder).join("share")
}

const SCAN_WORKERS: usize = 4;

/// Scans `clip_folder` for `.mp4`/`.mkv` clips, sorted newest-first, ignoring temp files & cache dir.
pub fn scan_clip_folder(
    clip_folder: &Path,
    ffprobe_exe: &Path,
    ffmpeg_exe: &Path,
) -> Result<Vec<ClipInfo>, LibraryError> {
    scan_clip_folder_with_pending(
        clip_folder,
        ffprobe_exe,
        ffmpeg_exe,
        &std::collections::HashMap::new(),
        ScanBudget::UNLIMITED,
    )
    .map(|scan| scan.clips)
}

/// How long a scan may spend on clips it never saw, each costing an ffprobe and an ffmpeg launch.
#[derive(Clone, Copy)]
pub struct ScanBudget {
    pub thumbnails: Duration,
    pub total: Duration,
}

impl ScanBudget {
    pub const UNLIMITED: Self = Self { thumbnails: Duration::MAX, total: Duration::MAX };
}

pub struct ClipScan {
    /// Newest first.
    pub clips: Vec<ClipInfo>,
    /// False when the time ran out with older clips still unread.
    pub complete: bool,
}

/// Like `scan_clip_folder`, but skips running `ffprobe` on any raw fMP4 clip currently undergoing
/// Stage 2 background remuxing (returning its seeded `ClipInfo` instead so raw fMP4 `tfdt`
/// timestamps and unused audio slots never pollute the UI or `.probe.json` cache).
pub fn scan_clip_folder_with_pending(
    clip_folder: &Path,
    ffprobe_exe: &Path,
    ffmpeg_exe: &Path,
    pending_remux: &std::collections::HashMap<String, Option<ClipInfo>>,
    budget: ScanBudget,
) -> Result<ClipScan, LibraryError> {
    let started = std::time::Instant::now();
    if !clip_folder.exists() {
        fs::create_dir_all(clip_folder)?;
    }
    let cache_dir = cache_dir_for_clips(clip_folder);
    fs::create_dir_all(&cache_dir)?;

    let mut entries: Vec<(PathBuf, u64, u64)> = Vec::new();
    for entry in fs::read_dir(clip_folder)?.flatten() {
        let path = entry.path();
        if !crate::sys::is_valid_clip_filename(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() < 1024 {
            continue;
        }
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

    let mut active_ids: HashSet<String> = HashSet::new();
    let mut has_unseeded_pending = false;
    for maybe_seeded in pending_remux.values() {
        match maybe_seeded {
            Some(seeded) => {
                active_ids.insert(seeded.id.to_ascii_lowercase());
            }
            None => {
                has_unseeded_pending = true;
            }
        }
    }

    for (path, size_bytes, modified_ms) in &entries {
        active_ids.insert(clip_cache_key(path, *size_bytes, *modified_ms).to_ascii_lowercase());
    }

    let describe = |(path, size_bytes, modified_ms): &(PathBuf, u64, u64)| -> Option<ClipInfo> {
        let (size_bytes, modified_ms) = (*size_bytes, *modified_ms);
        let norm_key = strip_verbatim_prefix(path).to_lowercase();
        if let Some(maybe_seeded) = pending_remux.get(&norm_key) {
            return maybe_seeded.clone();
        }
        let key = clip_cache_key(path, size_bytes, modified_ms);
        let probe = load_or_probe(path, size_bytes, modified_ms, &key, &cache_dir, ffprobe_exe);
        // Past the budget the list is shown without the missing pictures, see `fill_thumbnails`
        let thumb_path = if started.elapsed() < budget.thumbnails {
            ensure_thumbnail(path, &key, &cache_dir, ffmpeg_exe, probe.duration_secs)
        } else {
            Some(cache_dir.join(format!("{key}_hd.jpg"))).filter(|p| is_non_empty_file(p))
        };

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

        Some(ClipInfo {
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
        })
    };

    // Clips not cached yet cost one ffprobe + one ffmpeg launch each, so describe a few at a time.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let worker = || {
        let mut found = Vec::new();
        loop {
            if started.elapsed() > budget.total {
                return found;
            }
            let position = next.fetch_add(1, Ordering::Relaxed);
            let Some(entry) = entries.get(position) else {
                return found;
            };
            found.push((position, describe(entry)));
        }
    };
    let mut described: Vec<(usize, Option<ClipInfo>)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..entries.len().min(SCAN_WORKERS)).map(|_| s.spawn(worker)).collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    described.sort_by_key(|(position, _)| *position);
    let complete = described.len() == entries.len();
    let clips = described.into_iter().filter_map(|(_, clip)| clip).collect();

    if !has_unseeded_pending {
        let _ = prune_stale_cache(&cache_dir, &active_ids, SystemTime::now());
    }

    Ok(ClipScan { clips, complete })
}

/// Makes the thumbnails a scan left out, newest clips first, telling about each one as it is ready.
pub fn fill_thumbnails(
    clips: &[ClipInfo],
    clip_folder: &Path,
    ffmpeg_exe: &Path,
    on_ready: impl Fn(&ClipInfo, PathBuf) + Sync,
) {
    let cache_dir = cache_dir_for_clips(clip_folder);
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..SCAN_WORKERS {
            s.spawn(|| {
                while let Some(clip) = clips.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let path = Path::new(&clip.path);
                    if let Some(thumb) =
                        ensure_thumbnail(path, &clip.id, &cache_dir, ffmpeg_exe, clip.duration_secs)
                    {
                        on_ready(clip, thumb);
                    }
                }
            });
        }
    });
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

    match probe_clip_metadata(path, size_bytes, modified_ms, ffprobe_exe) {
        Ok(probed) => {
            if let Ok(json) = serde_json::to_string(&probed) {
                let tmp = unique_cache_temp_path(cache_dir, &format!("{key}_probe"), "json");
                if fs::write(&tmp, json).is_ok() {
                    if fs::rename(&tmp, &cache_file).is_err() {
                        let _ = fs::remove_file(&tmp);
                    }
                }
            }
            probed
        }
        Err(_) => ProbeCacheEntry {
            size_bytes,
            modified_ms,
            duration_secs: 0.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            audio_track_labels: vec!["Game/System".into()],
        },
    }
}

fn probe_clip_metadata(
    path: &Path,
    size_bytes: u64,
    modified_ms: u64,
    ffprobe_exe: &Path,
) -> Result<ProbeCacheEntry, LibraryError> {
    let output = crate::sys::output_managed(
        hidden_command(ffprobe_exe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(path),
    )?;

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
    let mut saw_video = false;
    let mut audio_labels: Vec<String> = Vec::new();
    let default_names = ["Game / System", "Microphone", "App Audio"];

    if let Some(streams) = v["streams"].as_array() {
        for s in streams {
            match s["codec_type"].as_str() {
                Some("video") => {
                    if saw_video || s["disposition"]["attached_pic"].as_u64() == Some(1) {
                        continue;
                    }
                    saw_video = true;
                    width = s["width"].as_u64().unwrap_or(1920) as u32;
                    height = s["height"].as_u64().unwrap_or(1080) as u32;
                    let parse_rate = |key: &str| -> Option<f64> {
                        let rate = s[key].as_str()?;
                        let (n, d) = rate.split_once('/')?;
                        let nv = n.parse::<f64>().ok()?;
                        let dv = d.parse::<f64>().ok()?;
                        (dv > 0.0 && nv > 0.0).then(|| (nv / dv).clamp(15.0, 120.0))
                    };
                    if let Some(parsed) = parse_rate("avg_frame_rate").or_else(|| parse_rate("r_frame_rate")) {
                        fps = parsed;
                    }
                }
                Some("audio") => {
                    let idx = audio_labels.len();
                    let is_valid_label = |t: &str| !t.is_empty() && !t.eq_ignore_ascii_case("SoundHandler");
                    let title = s["tags"]["title"]
                        .as_str()
                        .filter(|t| is_valid_label(t))
                        .or_else(|| s["tags"]["handler_name"].as_str().filter(|t| is_valid_label(t)))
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
    let flight_key = crate::sys::normalize_path_key(&thumb);
    with_artifact_flight(&flight_key, || {
        if is_non_empty_file(&thumb) {
            return Some(thumb.clone());
        }
        let tmp_thumb = unique_cache_temp_path(cache_dir, &format!("{key}_hd"), "jpg");
        let seek = (duration_secs * 0.25).clamp(0.0, 5.0);
        let ok = crate::sys::status_managed(
            hidden_command(ffmpeg_exe)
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
                    "-an",
                    "-sn",
                    "-dn",
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale='min(1280,iw)':-2:flags=lanczos",
                    "-q:v",
                    "2",
                ])
                .arg(&tmp_thumb),
        )
        .map(|s| s.success())
        .unwrap_or(false);

        if ok && is_non_empty_file(&tmp_thumb) {
            if fs::rename(&tmp_thumb, &thumb).is_err() {
                let _ = fs::remove_file(&tmp_thumb);
            }
            is_non_empty_file(&thumb).then(|| thumb.clone())
        } else {
            let _ = fs::remove_file(&tmp_thumb);
            is_non_empty_file(&thumb).then(|| thumb.clone())
        }
    })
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
    let Some(safe_id) = crate::sys::sanitize_clip_id(clip_id) else {
        return Err(LibraryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid clip id",
        )));
    };
    fs::create_dir_all(cache_dir)?;
    let count = frame_count.clamp(6, 30);
    let strip_path = cache_dir.join(format!("{safe_id}_strip_{count}_v3.jpg"));
    if is_non_empty_file(&strip_path) {
        return Ok(strip_path);
    }

    let flight_key = crate::sys::normalize_path_key(&strip_path);
    with_artifact_flight(&flight_key, || {
        if is_non_empty_file(&strip_path) {
            return Ok(strip_path.clone());
        }

        let dur = duration_secs.max(0.5);
        let fps = (count as f64) / dur;
        let tmp_path = unique_cache_temp_path(cache_dir, &format!("{safe_id}_strip_{count}_v3"), "jpg");
        let vf = format!(
            "fps={fps:.5}:round=near,tpad=stop={count}:stop_mode=clone,scale=160:90:force_original_aspect_ratio=increase,crop=160:90,tile={count}x1"
        );

        let mut cmd = hidden_command(ffmpeg_exe);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
        // With 0.5s GOP keyframes, clips >= 10s already have ~20+ keyframes for fast nokey filmstrip decode.
        // Fall back to full decode if a sparse-GOP legacy clip fails to produce the strip.
        let use_nokey = dur >= 10.0;
        if use_nokey {
            cmd.args(["-skip_frame", "nokey"]);
        }
        let mut output = crate::sys::output_managed(
            cmd.arg("-i")
                .arg(clip_path)
                .args(["-an", "-sn", "-dn", "-frames:v", "1", "-vf", &vf, "-q:v", "5"])
                .arg(&tmp_path),
        )?;

        if use_nokey && (!output.status.success() || !is_non_empty_file(&tmp_path)) {
            let _ = fs::remove_file(&tmp_path);
            output = crate::sys::output_managed(
                hidden_command(ffmpeg_exe)
                    .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
                    .arg(clip_path)
                    .args(["-an", "-sn", "-dn", "-frames:v", "1", "-vf", &vf, "-q:v", "5"])
                    .arg(&tmp_path),
            )?;
        }

        if !output.status.success() || !is_non_empty_file(&tmp_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(LibraryError::ProbeFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        if let Err(e) = fs::rename(&tmp_path, &strip_path) {
            let _ = fs::remove_file(&tmp_path);
            if !is_non_empty_file(&strip_path) {
                return Err(LibraryError::Io(e));
            }
        }
        Ok(strip_path.clone())
    })
}

/// Generates (or returns cached) a white-on-transparent loudness graph of all tracks mixed, so
/// shouts and laughs can be spotted on the timeline without playing the clip.
pub fn ensure_timeline_waveform(
    clip_path: &Path,
    clip_id: &str,
    cache_dir: &Path,
    ffmpeg_exe: &Path,
    track_count: usize,
) -> Result<PathBuf, LibraryError> {
    let safe_id = crate::sys::sanitize_clip_id(clip_id).ok_or_else(|| {
        LibraryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid clip id",
        ))
    })?;
    if track_count == 0 {
        return Err(LibraryError::FfmpegFailed("The clip has no audio".into()));
    }
    fs::create_dir_all(cache_dir)?;
    // Named like the filmstrip so cache pruning covers it
    let stem = format!("{safe_id}_strip_wave_v1");
    let out = cache_dir.join(format!("{stem}.png"));
    with_artifact_flight(&crate::sys::normalize_path_key(&out), || {
        if is_non_empty_file(&out) {
            return Ok(out.clone());
        }
        let inputs: String = (0..track_count).map(|i| format!("[0:a:{i}]")).collect();
        let graph = format!(
            "{inputs}amix=inputs={track_count}:duration=longest:normalize=0,aresample=8000,aformat=channel_layouts=mono,showwavespic=s=2400x80:colors=white:scale=sqrt:filter=peak"
        );
        let tmp = unique_cache_temp_path(cache_dir, &stem, "png");
        let output = crate::sys::output_managed(
            hidden_command(ffmpeg_exe)
                .args(["-y", "-hide_banner", "-loglevel", "error", "-vn", "-i"])
                .arg(clip_path)
                .args(["-filter_complex", &graph, "-frames:v", "1"])
                .arg(&tmp),
        )?;
        if !output.status.success() || !is_non_empty_file(&tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(LibraryError::FfmpegFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        if let Err(e) = fs::rename(&tmp, &out) {
            let _ = fs::remove_file(&tmp);
            if !is_non_empty_file(&out) {
                return Err(LibraryError::Io(e));
            }
        }
        Ok(out.clone())
    })
}

/// Reads exact duration in seconds directly from an MP4 `moov -> mvhd` box (<0.1ms, zero subprocess).
/// Handles both 32-bit and 64-bit (`size == 1`) boxes and both `mvhd` v0 and v1.
fn read_mp4_mvhd_duration_secs(path: &Path) -> Option<f64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();

    fn read_box_header(
        file: &mut fs::File,
        pos: u64,
        limit: u64,
    ) -> Option<(u64, u64, [u8; 4])> {
        if pos + 8 > limit {
            return None;
        }
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr).ok()?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_len) = if size32 == 1 {
            if pos + 16 > limit {
                return None;
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext).ok()?;
            (u64::from_be_bytes(ext), 16)
        } else if size32 == 0 {
            (limit.saturating_sub(pos), 8)
        } else {
            (size32, 8)
        };
        let Some(end) = pos.checked_add(box_size) else {
            return None;
        };
        if box_size < header_len || end > limit {
            return None;
        }
        Some((pos + header_len, end, box_type))
    }

    let mut pos = 0u64;
    while pos < file_len {
        let (payload_start, box_end, box_type) = read_box_header(&mut file, pos, file_len)?;
        if &box_type == b"moov" {
            let mut child_pos = payload_start;
            while child_pos < box_end {
                let (c_payload, c_end, c_type) = read_box_header(&mut file, child_pos, box_end)?;
                if &c_type == b"mvhd" {
                    let avail = (c_end - c_payload) as usize;
                    if avail < 20 {
                        return None;
                    }
                    let to_read = avail.min(32);
                    let mut buf = vec![0u8; to_read];
                    file.seek(SeekFrom::Start(c_payload)).ok()?;
                    file.read_exact(&mut buf).ok()?;
                    let version = buf[0];
                    if version == 0 && to_read >= 20 {
                        let timescale = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
                        let duration = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
                        if timescale > 0 && duration > 0 {
                            return Some(duration as f64 / timescale as f64);
                        }
                    } else if version == 1 && to_read >= 32 {
                        let timescale = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
                        let duration = u64::from_be_bytes([
                            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
                        ]);
                        if timescale > 0 && duration > 0 {
                            return Some(duration as f64 / timescale as f64);
                        }
                    }
                    return None;
                }
                child_pos = c_end;
            }
            return None;
        }
        pos = box_end;
    }
    None
}

/// Seeds `.probe.json` from already-known capture metadata + exact MP4 `mvhd` duration and builds
/// a `ClipInfo` in <1ms without spawning `ffprobe` or rescanning the clips folder.
/// If `mvhd` cannot be parsed, returns the immediate `ClipInfo` with `fallback_duration_secs`
/// without writing `.probe.json` so background prewarm runs authoritative `ffprobe`.
pub fn seed_clip_info_fast(
    clip_path: &Path,
    clip_folder: &Path,
    fallback_duration_secs: f64,
    width: u32,
    height: u32,
    fps: f64,
    audio_track_labels: Vec<String>,
) -> Option<ClipInfo> {
    let meta = fs::metadata(clip_path).ok()?;
    let size_bytes = meta.len();
    if size_bytes < 1024 {
        return None;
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

    let exact_duration = read_mp4_mvhd_duration_secs(clip_path);
    let duration_secs = exact_duration.unwrap_or(fallback_duration_secs).max(0.1);

    if exact_duration.is_some() {
        let entry = ProbeCacheEntry {
            size_bytes,
            modified_ms,
            duration_secs,
            width,
            height,
            fps,
            audio_track_labels: audio_track_labels.clone(),
        };
        let cache_file = cache_dir.join(format!("{key}.probe.json"));
        if let Ok(json) = serde_json::to_string(&entry) {
            let tmp = unique_cache_temp_path(&cache_dir, &format!("{key}_probe"), "json");
            if fs::write(&tmp, json).is_ok() {
                if fs::rename(&tmp, &cache_file).is_err() {
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
    }

    let thumb_path = cache_dir.join(format!("{key}_hd.jpg"));
    let audio_tracks = audio_track_labels
        .into_iter()
        .enumerate()
        .map(|(idx, label)| AudioTrackInfo {
            track_index: idx,
            label,
            preview_path: None,
        })
        .collect();

    Some(ClipInfo {
        id: key,
        file_name: clip_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        path: clip_path.to_string_lossy().to_string(),
        created_ms: modified_ms,
        size_bytes,
        duration_secs,
        width,
        height,
        fps,
        thumbnail_path: is_non_empty_file(&thumb_path)
            .then(|| thumb_path.to_string_lossy().to_string()),
        audio_tracks,
    })
}

/// Pre-warms probe metadata, thumbnail, 20-frame timeline filmstrip, and demuxed `.m4a`
/// preview tracks in the background right after a clip is created so Quick Editor opens instantly.
pub fn prewarm_clip_cache(
    clip_path: &Path,
    clip_folder: &Path,
    ffprobe_exe: &Path,
    ffmpeg_exe: &Path,
) {
    prewarm_clip_cache_with_thumb_cb(clip_path, clip_folder, ffprobe_exe, ffmpeg_exe, |_, _| {});
}

/// Same as `prewarm_clip_cache`, invoking `on_thumb(clip_id, thumb_path)` as soon as the HD
/// thumbnail is ready, then generating the timeline filmstrip and `.m4a` audio tracks in parallel.
pub fn prewarm_clip_cache_with_thumb_cb<F>(
    clip_path: &Path,
    clip_folder: &Path,
    ffprobe_exe: &Path,
    ffmpeg_exe: &Path,
    on_thumb: F,
) where
    F: FnOnce(&str, &Path),
{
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

    // Thumbnail, filmstrip, and audio demux are independent read-only passes — run all 3 concurrently.
    let audio_count = probe.audio_track_labels.len();
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = ensure_timeline_filmstrip(
                clip_path,
                &key,
                &cache_dir,
                ffmpeg_exe,
                probe.duration_secs,
                20,
            );
        });
        if audio_count > 0 {
            s.spawn(|| {
                let _ = ensure_preview_audio_tracks(
                    clip_path,
                    &key,
                    &cache_dir,
                    ffmpeg_exe,
                    audio_count,
                );
            });
        }
        if let Some(thumb) =
            ensure_thumbnail(clip_path, &key, &cache_dir, ffmpeg_exe, probe.duration_secs)
        {
            on_thumb(&key, &thumb);
        }
    });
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
    let Some(safe_id) = crate::sys::sanitize_clip_id(clip_id) else {
        return Err(LibraryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid clip id",
        )));
    };
    fs::create_dir_all(cache_dir)?;
    let flight_key = format!(
        "audio::{}::{safe_id}",
        crate::sys::normalize_path_key(cache_dir)
    );
    with_artifact_flight(&flight_key, || {
        let mut paths = Vec::with_capacity(track_count);
        let mut missing_indices = Vec::new();

        for i in 0..track_count {
            let out = preview_audio_cache_path(cache_dir, safe_id, i);
            if !is_non_empty_file(&out) {
                let tmp = unique_cache_temp_path(cache_dir, &format!("{safe_id}_track_{i}_v2"), "m4a");
                missing_indices.push((i, tmp, out.clone()));
            }
            paths.push(out.to_string_lossy().to_string());
        }

        if missing_indices.is_empty() {
            return Ok(paths);
        }

        // Single FFmpeg invocation demuxes all missing tracks into unique temp files,
        // then atomically renames them so concurrent callers never corrupt the AAC stream.
        let mut cmd = hidden_command(ffmpeg_exe);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(clip_path);

        for (idx, tmp, _) in &missing_indices {
            cmd.args(["-map", &format!("0:a:{idx}"), "-vn", "-c:a", "copy"])
                .arg(tmp);
        }

        let output = crate::sys::output_managed(&mut cmd)?;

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
                if let Err(e) = fs::rename(tmp, out) {
                    let _ = fs::remove_file(tmp);
                    if !is_non_empty_file(out) {
                        return Err(LibraryError::Io(e));
                    }
                }
            } else {
                let _ = fs::remove_file(tmp);
                if !is_non_empty_file(out) {
                    return Err(LibraryError::FfmpegFailed(
                        "Extracted audio preview track was empty".to_string(),
                    ));
                }
            }
        }

        Ok(paths)
    })
}

static RECYCLE_OP_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

fn recycle_lock() -> std::sync::MutexGuard<'static, ()> {
    RECYCLE_OP_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn delete_clip(clip_path: &Path) -> Result<(), LibraryError> {
    let _guard = recycle_lock();
    if !clip_path.exists() {
        return Ok(());
    }
    if !clip_path.is_file() {
        return Err(LibraryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Refusing to delete non-file path",
        )));
    }
    #[cfg(windows)]
    {
        // A filmstrip or waveform of a clip opened a moment ago may still be reading the file
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            match move_to_recycle_bin_win32(clip_path) {
                Ok(()) => return Ok(()),
                Err(e) if std::time::Instant::now() >= deadline => return Err(e),
                Err(_) if !clip_path.exists() => return Ok(()),
                Err(_) => std::thread::sleep(Duration::from_millis(150)),
            }
        }
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(clip_path)?;
        Ok(())
    }
}

/// Parses a Windows Recycle Bin `$I` metadata file (v1 or v2) and returns the original full path.
pub fn parse_recycle_bin_i_file(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 28 {
        return None;
    }
    let version = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let utf16_slice = match version {
        2 => {
            let char_len = u32::from_le_bytes(bytes[24..28].try_into().ok()?) as usize;
            let byte_len = char_len.checked_mul(2)?;
            let end = 28usize.checked_add(byte_len)?.min(bytes.len());
            &bytes[28..end]
        }
        1 => &bytes[24..bytes.len().min(24 + 520)],
        _ => return None,
    };
    let mut units = Vec::with_capacity(utf16_slice.len() / 2);
    for pair in utf16_slice.chunks_exact(2) {
        let u = u16::from_le_bytes([pair[0], pair[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    if units.is_empty() {
        return None;
    }
    String::from_utf16(&units).ok()
}

/// Restores a previously recycled clip back to `original_path` from the Windows Recycle Bin.
/// Serialized with `delete_clip` so instant Ctrl+Z right after deleting never races.
pub fn restore_deleted_clip(original_path: &Path) -> Result<(), LibraryError> {
    let _guard = recycle_lock();
    if original_path.exists() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        let normalized_target = normalize_windows_shell_path(original_path);
        let target_lower = normalized_target.to_ascii_lowercase();
        let drive_prefix = normalized_target
            .get(0..3)
            .filter(|p| p.ends_with(":\\"))
            .ok_or_else(|| {
                LibraryError::Io(std::io::Error::other(
                    "cannot determine drive root for Recycle Bin restore",
                ))
            })?;
        let recycle_root = PathBuf::from(format!("{drive_prefix}$Recycle.Bin"));
        if !recycle_root.is_dir() {
            return Err(LibraryError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Recycle Bin folder not found",
            )));
        }

        let mut best: Option<(std::time::SystemTime, PathBuf, PathBuf)> = None;
        for sid_entry in fs::read_dir(&recycle_root)?.flatten() {
            let sid_dir = sid_entry.path();
            if !sid_dir.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&sid_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("$I") && !name.starts_with("$i") {
                    continue;
                }
                let i_path = entry.path();
                let Ok(bytes) = fs::read(&i_path) else {
                    continue;
                };
                let Some(orig) = parse_recycle_bin_i_file(&bytes) else {
                    continue;
                };
                if orig.to_ascii_lowercase() != target_lower {
                    continue;
                }
                let r_name = format!("$R{}", &name[2..]);
                let r_path = sid_dir.join(r_name);
                if !r_path.is_file() {
                    continue;
                }
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                if best.as_ref().map(|(t, _, _)| mtime > *t).unwrap_or(true) {
                    best = Some((mtime, i_path, r_path));
                }
            }
        }

        let Some((_, i_path, r_path)) = best else {
            return Err(LibraryError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Clip not found in Recycle Bin",
            )));
        };

        if let Some(parent) = original_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::rename(&r_path, original_path)?;
        let _ = fs::remove_file(&i_path);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err(LibraryError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Recycle Bin restore is Windows-only",
        )))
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
    fn test_scan_out_of_time_reports_unread_clips() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.mp4"), vec![0u8; 4096]).unwrap();
        let none = std::collections::HashMap::new();
        let exe = Path::new("missing.exe");
        let spent = ScanBudget { thumbnails: Duration::ZERO, total: Duration::ZERO };
        let scan = scan_clip_folder_with_pending(dir.path(), exe, exe, &none, spent).unwrap();
        assert!(scan.clips.is_empty() && !scan.complete);

        let all = ScanBudget::UNLIMITED;
        let scan = scan_clip_folder_with_pending(dir.path(), exe, exe, &none, all).unwrap();
        assert!(scan.clips.len() == 1 && scan.complete);
    }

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
    fn test_only_old_export_leftovers_are_swept() {
        let dir = tempdir().unwrap();
        let names = [
            ".Clip_a.edit_1.tmp.mp4",
            ".Rec_a.raw.h264.tmp",
            "Clip_a.mp4",
            "my.edit_1.tmp.mp4",
        ];
        for name in names {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        let now = SystemTime::now();
        assert_eq!(remove_stale_clip_temps(dir.path(), now), 0);
        let later = now + Duration::from_secs(2 * 3600);
        assert_eq!(remove_stale_clip_temps(dir.path(), later), 1);
        assert!(!dir.path().join(names[0]).exists());
        assert!(names[1..].iter().all(|n| dir.path().join(n).exists()));
    }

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

    #[test]
    fn test_parse_recycle_bin_i_file_v2() {
        let path = r"E:\Clips\Clip_19-12-26_13-57-23.mp4";
        let utf16: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut buf = Vec::new();
        buf.extend_from_slice(&2u64.to_le_bytes()); // version 2
        buf.extend_from_slice(&12345u64.to_le_bytes()); // original size
        buf.extend_from_slice(&0u64.to_le_bytes()); // deleted timestamp
        buf.extend_from_slice(&(utf16.len() as u32).to_le_bytes());
        for u in utf16 {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(parse_recycle_bin_i_file(&buf).as_deref(), Some(path));
    }

    fn make_mp4_box(tag: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn test_read_mp4_mvhd_duration_and_seed_clip_info_fast() {
        let dir = tempdir().unwrap();

        // Small file (<1 KB) is rejected
        let tiny = dir.path().join("tiny.mp4");
        fs::write(&tiny, b"tiny").unwrap();
        assert!(seed_clip_info_fast(&tiny, dir.path(), 5.0, 1920, 1080, 60.0, vec![]).is_none());

        // Valid MP4 header with mvhd v0 (timescale=1000, duration=148750 -> 148.75s)
        let mut mvhd_payload = vec![0u8; 20];
        mvhd_payload[0] = 0; // version 0
        mvhd_payload[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_payload[16..20].copy_from_slice(&148_750u32.to_be_bytes());
        let ftyp = make_mp4_box(*b"ftyp", b"isom");
        let moov = make_mp4_box(*b"moov", &make_mp4_box(*b"mvhd", &mvhd_payload));
        let mdat = make_mp4_box(*b"mdat", &vec![0u8; 2048]);
        let clip_path = dir.path().join("clip.mp4");
        fs::write(&clip_path, [ftyp, moov, mdat].concat()).unwrap();

        let seeded = seed_clip_info_fast(
            &clip_path,
            dir.path(),
            150.0, // fallback estimate should be overridden by exact mvhd 148.75s
            1920,
            1080,
            60.0,
            vec!["Game/System".into(), "Mic".into()],
        )
        .expect("expected seeded ClipInfo");
        assert!((seeded.duration_secs - 148.75).abs() < 1e-6);
        assert_eq!(seeded.audio_tracks.len(), 2);

        // Verify load_or_probe hits the seeded .probe.json without invoking ffprobe
        let meta = fs::metadata(&clip_path).unwrap();
        let modified_ms = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let cache_dir = cache_dir_for_clips(dir.path());
        let cached = load_or_probe(
            &clip_path,
            meta.len(),
            modified_ms,
            &seeded.id,
            &cache_dir,
            Path::new("nonexistent-ffprobe"),
        );
        assert!((cached.duration_secs - 148.75).abs() < 1e-6);
        assert_eq!(cached.audio_track_labels, vec!["Game/System", "Mic"]);
    }

    #[test]
    fn test_remove_old_shares_keeps_recent_copies_and_clips() {
        let dir = tempfile::tempdir().unwrap();
        let share = share_dir_for_clips(dir.path());
        fs::create_dir_all(&share).unwrap();
        let cut = share.join("Clip_1_cut.mp4");
        fs::write(&cut, b"x").unwrap();
        let clip = dir.path().join("Clip_1.mp4");
        fs::write(&clip, b"x").unwrap();
        let now = SystemTime::now();
        assert_eq!(remove_old_shares(dir.path(), now), 0);
        assert_eq!(remove_old_shares(dir.path(), now + Duration::from_secs(25 * 3600)), 1);
        assert!(!cut.exists() && clip.exists());
    }

    #[test]
    fn test_prune_stale_cache_respects_grace_and_active_ids() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join(".quickclipping_cache");
        fs::create_dir_all(&cache).unwrap();

        let now = SystemTime::now();
        let two_hours = Duration::from_secs(2 * 3600);
        let twenty_five_hours = Duration::from_secs(25 * 3600);
        let two_min = Duration::from_secs(2 * 60);
        let ten_min = Duration::from_secs(10 * 60);

        let write_aged = |name: &str, mtime: SystemTime| -> PathBuf {
            let p = cache.join(name);
            let f = fs::File::create(&p).unwrap();
            f.set_modified(mtime).unwrap();
            p
        };

        let active_id = "0123456789abcdef";
        let stale_id = "fedcba9876543210";

        let keep_active = write_aged(&format!("{active_id}.probe.json"), now - twenty_five_hours);
        let keep_recent_stale = write_aged(&format!("{stale_id}_hd.jpg"), now - two_hours);
        let drop_old_stale = write_aged(&format!("{stale_id}_strip_20_v2.jpg"), now - twenty_five_hours);
        let drop_old_track = write_aged(&format!("{stale_id}_track_0_v2.m4a"), now - twenty_five_hours);
        let keep_fresh_tmp = write_aged(".work.cache_1.tmp.jpg", now - two_min);
        let drop_old_tmp = write_aged(".work.cache_2.tmp.jpg", now - ten_min);
        let keep_future = write_aged(&format!("{stale_id}.probe.json"), now + two_hours);
        let keep_unknown = write_aged("custom_notes.txt", now - twenty_five_hours);
        let keep_dir = cache.join("subdir");
        fs::create_dir_all(&keep_dir).unwrap();

        let mut active = HashSet::new();
        active.insert(active_id.to_string());
        let removed = prune_stale_cache(&cache, &active, now);

        assert_eq!(removed, 3);
        assert!(keep_active.exists());
        assert!(keep_recent_stale.exists());
        assert!(!drop_old_stale.exists());
        assert!(!drop_old_track.exists());
        assert!(keep_fresh_tmp.exists());
        assert!(!drop_old_tmp.exists());
        assert!(keep_future.exists());
        assert!(keep_unknown.exists());
        assert!(keep_dir.exists());
    }

    #[test]
    fn test_singleflight_guard_serializes_same_key() {
        use std::sync::atomic::AtomicUsize;

        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let key = format!("test_singleflight_{}", std::process::id());

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let active = Arc::clone(&active);
                let max_seen = Arc::clone(&max_seen);
                let key = key.clone();
                std::thread::spawn(move || {
                    with_artifact_flight(&key, || {
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_seen.fetch_max(cur, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(25));
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_seen.load(Ordering::SeqCst), 1);
        assert!(
            !ARTIFACT_FLIGHT
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .contains_key(&key),
            "singleflight map entry must be removed after all callers finish"
        );
    }
}
