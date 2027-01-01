use crate::capture::audio::{list_audio_input_devices, AudioDeviceInfo};
use crate::capture::{CaptureEngine, CaptureStatus};
use crate::clipboard::copy_file_to_clipboard;
use crate::config::AppSettings;
use crate::sys::{
    ffmpeg_exe, ffprobe_exe, focus_main_window, is_non_empty_file, is_valid_clip_file,
    normalize_path_key, unique_temp_path, validate_path_in_roots,
};
use crate::media::compress::{
    compute_compression_plan, execute_export_cancellable_with_priority, resolve_kept_segments,
    AudioTrackMix, CompressionPlan, EditTimeline, ExportRequest, ExportResult,
};
use crate::media::library::{
    cache_dir_for_clips, delete_clip, ensure_preview_audio_tracks, ensure_timeline_filmstrip,
    ensure_timeline_waveform, share_dir_for_clips,
    prewarm_clip_cache, prewarm_clip_cache_with_thumb_cb,
    restore_deleted_clip, reveal_in_explorer, seed_clip_info_fast, ClipInfo,
};
use serde::Serialize;
use crate::media::library::{scan_clip_folder_with_pending, ClipScan, ScanBudget};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use tauri::{AppHandle, Emitter, Manager, State};

struct PendingRemux {
    pending_id: Option<String>,
    cancel: AtomicBool,
    done: (Mutex<bool>, Condvar),
    seeded_clip: Option<ClipInfo>,
}

static PENDING_REMUXES: OnceLock<Mutex<HashMap<String, Arc<PendingRemux>>>> = OnceLock::new();
static ACTIVE_SAVE: OnceLock<Mutex<Option<(String, ClipInfo)>>> = OnceLock::new();
static PREWARM_SLOTS: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
const MAX_CONCURRENT_PREWARMS: usize = 2;

struct PrewarmPermit;

impl PrewarmPermit {
    fn acquire() -> Self {
        let (lock, cvar) = PREWARM_SLOTS.get_or_init(|| (Mutex::new(0), Condvar::new()));
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_CONCURRENT_PREWARMS {
            active = cvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        Self
    }
}

impl Drop for PrewarmPermit {
    fn drop(&mut self) {
        let (lock, cvar) = PREWARM_SLOTS.get_or_init(|| (Mutex::new(0), Condvar::new()));
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cvar.notify_one();
    }
}

fn validate_export_paths(
    input_path: &str,
    output_path: &str,
    clip_folder: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    let roots = [clip_folder.to_path_buf()];
    let orig_input = validate_path_in_roots(Path::new(input_path), &roots, true)
        .map_err(|e| e.to_string())?;
    let orig_output = validate_path_in_roots(Path::new(output_path), &roots, false)
        .map_err(|e| e.to_string())?;
    if !crate::sys::is_valid_clip_filename(&orig_output) {
        return Err("Export output must be a valid .mp4 or .mkv clip filename".to_string());
    }
    Ok((
        PathBuf::from(crate::sys::strip_verbatim_prefix(&orig_input)),
        PathBuf::from(crate::sys::strip_verbatim_prefix(&orig_output)),
    ))
}

/// Validates a clip path sent by the frontend: inside the clip folder and named like a clip.
fn validate_clip_path(path: &str, clip_folder: &Path, must_exist: bool) -> Result<PathBuf, String> {
    let p = validate_path_in_roots(Path::new(path), &[clip_folder.to_path_buf()], must_exist)
        .map_err(|e| e.to_string())?;
    if !crate::sys::is_valid_clip_filename(&p) {
        return Err("Not a clip file".to_string());
    }
    Ok(p)
}

/// Moves a finished export over the original clip. If another program keeps the original locked
/// (e.g. an upload in progress), the export is saved next to it instead of being thrown away.
fn commit_export(tmp: &Path, target: &Path, attempts: usize) -> Result<PathBuf, String> {
    let Err(err) =
        crate::sys::replace_file_atomically_cancellable(tmp, target, attempts, 75, None)
    else {
        return Ok(target.to_path_buf());
    };
    let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let ext = target.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let sibling = (1..1000)
        .map(|n| {
            let suffix = if n == 1 { String::new() } else { format!("_{n}") };
            target.with_file_name(format!("{stem}_edited{suffix}.{ext}"))
        })
        .find(|p| !p.exists());
    if let Some(sibling) = sibling {
        if std::fs::rename(tmp, &sibling).is_ok() {
            return Ok(sibling);
        }
    }
    let _ = std::fs::remove_file(tmp);
    Err(err.to_string())
}

/// Puts a finished export where it was asked to go. A clipboard failure is reported in the result,
/// never as an export failure: the file is already in place by then.
async fn deliver_export(
    tmp: PathBuf,
    delivery: Delivery,
    mut result: ExportResult,
) -> Result<ExportResult, String> {
    tokio::task::spawn_blocking(move || {
        let (saved, copy) = match delivery {
            Delivery::Replace(original) => (commit_export(&tmp, &original, 40)?, false),
            Delivery::Share(target) => (move_export(&tmp, &target)?, true),
            Delivery::File(target) => {
                let saved = move_export(&tmp, &target)?;
                *LAST_SAVED_AS.lock().unwrap() = Some(saved.clone());
                (saved, false)
            }
        };
        if copy {
            result.copy_error = copy_file_to_clipboard(&saved).err().map(|e| e.to_string());
        }
        result.output_path = saved.to_string_lossy().to_string();
        Ok(result)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Refreshes the library when an export landed in it, and drops old pasted copies.
fn after_delivery(
    app: &AppHandle,
    result: &ExportResult,
    destination: ExportDestination,
    clip_folder: PathBuf,
) {
    let saved = PathBuf::from(&result.output_path);
    if destination == ExportDestination::Clipboard {
        std::thread::spawn(move || {
            crate::media::library::remove_old_shares(&clip_folder, std::time::SystemTime::now());
        });
    } else if saved
        .parent()
        .is_some_and(|dir| normalize_path_key(dir) == normalize_path_key(&clip_folder))
    {
        spawn_prewarm_clip_cache(saved, clip_folder);
        let _ = app.emit("clips-changed", &result.output_path);
    }
}

/// Where the editor asked an export to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportDestination {
    /// A copy ready to paste. The original clip is not touched.
    Clipboard,
    /// A file the user picks in the native save dialog. The original clip is not touched.
    SaveAs,
    /// Overwrites the original clip.
    Replace,
}

enum Delivery {
    Replace(PathBuf),
    Share(PathBuf),
    File(PathBuf),
}

/// Moves a finished export to `target`, copying when it is on another drive. The target only ever
/// appears complete, and the temp file never outlives a failure.
fn move_export(tmp: &Path, target: &Path) -> Result<PathBuf, String> {
    let moved = target
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| crate::sys::replace_file_atomically(tmp, target))
        .or_else(|err| {
            if err.kind() != std::io::ErrorKind::CrossesDevices {
                return Err(err);
            }
            let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
            let staged = unique_temp_path(target, "export", 2, ext);
            let res = std::fs::copy(tmp, &staged)
                .and_then(|_| crate::sys::replace_file_atomically(&staged, target));
            let _ = std::fs::remove_file(if res.is_ok() { tmp } else { &staged });
            res
        });
    match moved {
        Ok(()) => Ok(target.to_path_buf()),
        Err(e) => {
            let _ = std::fs::remove_file(tmp);
            Err(format!("Could not save the export: {e}"))
        }
    }
}

/// Picks an unused `<clip>_cut.mp4` name. Names are never reused while the file exists, because an
/// earlier copy may still be uploading.
fn next_share_path(clip_folder: &Path, clip: &Path) -> PathBuf {
    let dir = share_dir_for_clips(clip_folder);
    let stem = clip.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let ext = clip.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    (1..10_000)
        .map(|n| {
            let suffix = if n == 1 { String::new() } else { format!("_{n}") };
            dir.join(format!("{stem}_cut{suffix}.{ext}"))
        })
        .find(|p| !p.exists())
        .unwrap_or_else(|| dir.join(format!("{stem}_cut.{ext}")))
}

/// Last file written through the save dialog: its folder is offered next time, and the editor may
/// show it in Explorer although it is outside the clip folder.
static LAST_SAVED_AS: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Asks where to save with the native dialog. The path never comes from the web page.
async fn pick_export_path(app: &AppHandle, clip: &Path) -> Result<PathBuf, String> {
    use tauri_plugin_dialog::DialogExt;
    let stem = clip.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let ext = clip
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4")
        .to_ascii_lowercase();
    let mut dialog = app
        .dialog()
        .file()
        .set_title("Save clip as")
        .set_file_name(format!("{stem}_cut.{ext}"))
        .add_filter("Video", &[ext.as_str()]);
    // Windows would suggest Documents, which OneDrive often uploads
    let last_dir = LAST_SAVED_AS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .filter(|d| d.is_dir());
    if let Some(dir) = last_dir.or_else(|| app.path().video_dir().ok()) {
        dialog = dialog.set_directory(dir);
    }
    if let Some(window) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&window);
    }
    let picked = tokio::task::spawn_blocking(move || dialog.blocking_save_file())
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Save cancelled.")?
        .into_path()
        .map_err(|e| e.to_string())?;
    let typed = picked.clone();
    let picked = with_extension(picked, &ext);
    if picked != typed && picked.exists() {
        // Windows only asked about the name as typed
        let name = picked.file_name().unwrap_or_default().to_string_lossy().to_string();
        return Err(format!("{name} already exists. Pick another name."));
    }
    if normalize_path_key(&picked) == normalize_path_key(clip) {
        return Err("Pick another name, or use Replace Original to overwrite this clip.".into());
    }
    Ok(picked)
}

/// Appends `ext` when the typed name does not end with it ("v1.2" becomes "v1.2.mp4").
fn with_extension(path: PathBuf, ext: &str) -> PathBuf {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
        return path;
    }
    let mut name = path.into_os_string();
    name.push(format!(".{ext}"));
    PathBuf::from(name)
}

fn active_save_slot() -> &'static Mutex<Option<(String, ClipInfo)>> {
    ACTIVE_SAVE.get_or_init(|| Mutex::new(None))
}

struct ActiveSaveGuard {
    pending_id: String,
}

impl ActiveSaveGuard {
    fn set(pending_id: String, clip: ClipInfo) -> Self {
        *active_save_slot().lock().unwrap() = Some((pending_id.clone(), clip));
        Self { pending_id }
    }
}

impl Drop for ActiveSaveGuard {
    fn drop(&mut self) {
        let mut slot = active_save_slot().lock().unwrap();
        if slot.as_ref().is_some_and(|(id, _)| id == &self.pending_id) {
            *slot = None;
        }
    }
}

fn pending_remux_map() -> &'static Mutex<HashMap<String, Arc<PendingRemux>>> {
    PENDING_REMUXES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalize_clip_key(path: &Path) -> String {
    crate::sys::strip_verbatim_prefix(path).to_lowercase()
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_clearing_the_slot_never_cancels_an_adopted_prebake() {
        use super::{InFlightPrebake, PrebakeSlot};
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::sync::Arc;
        let cancel = Arc::new(AtomicBool::new(false));
        let inflight = |id| InFlightPrebake {
            id,
            signature: "s".into(),
            input_path: "a.mp4".into(),
            temp_path: "t.mp4".into(),
            cancel: Arc::clone(&cancel),
            progress_bits: Arc::new(AtomicU32::new(0)),
            emit_progress: Arc::new(AtomicBool::new(false)),
            done_rx: tokio::sync::watch::channel(None).1,
        };
        let mut slot = PrebakeSlot::default();
        slot.in_flight = Some(inflight(1));
        assert!(slot.adopt_in_flight().is_some());
        slot.clear();
        assert!(!cancel.load(Ordering::SeqCst));
        assert!(slot.release_adopted(1));
        assert!(!slot.release_adopted(1));

        slot.in_flight = Some(inflight(2));
        slot.clear();
        assert!(cancel.load(Ordering::SeqCst));
    }

    use super::{
        commit_export, move_export, next_share_path, normalize_clip_key, validate_clip_path,
        validate_export_paths, with_extension,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn test_share_exports_never_touch_the_original_or_reuse_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Clip_1.mp4");
        std::fs::write(&clip, b"original").unwrap();

        let first = next_share_path(dir.path(), &clip);
        assert_eq!(first.file_name().unwrap(), "Clip_1_cut.mp4");
        let tmp = dir.path().join(".Clip_1.edit.tmp.mp4");
        std::fs::write(&tmp, b"cut").unwrap();
        assert_eq!(move_export(&tmp, &first).unwrap(), first);

        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&first).unwrap(), b"cut");
        assert_eq!(std::fs::read(&clip).unwrap(), b"original");
        let second = next_share_path(dir.path(), &clip);
        assert_eq!(second.file_name().unwrap(), "Clip_1_cut_2.mp4");
        // Pasting again later must be allowed by the same path check used for clips
        assert!(validate_clip_path(first.to_str().unwrap(), dir.path(), true).is_ok());
    }

    #[test]
    fn test_failed_move_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("t.mp4");
        std::fs::write(&tmp, b"cut").unwrap();
        let blocked = dir.path().join("taken");
        std::fs::create_dir_all(blocked.join("x")).unwrap();
        assert!(move_export(&tmp, &blocked).is_err());
        assert!(!tmp.exists());
    }

    #[test]
    fn test_save_as_always_gets_the_video_extension() {
        let ext = |p: &str| with_extension(PathBuf::from(p), "mp4").to_string_lossy().to_string();
        assert_eq!(ext("funny"), "funny.mp4");
        assert_eq!(ext("v1.2"), "v1.2.mp4");
        assert_eq!(ext("a.MP4"), "a.MP4");
    }

    #[test]
    fn test_normalize_clip_key_is_unicode_case_insensitive() {
        let a = Path::new(r"\\?\C:\Vídeos\ÁLBUM\Clip.MP4");
        let b = Path::new(r"C:\vídeos\álbum\clip.mp4");
        assert_eq!(normalize_clip_key(a), normalize_clip_key(b));
    }

    #[test]
    fn test_locked_original_keeps_export_next_to_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Clip_a.mp4");
        let tmp = dir.path().join(".Clip_a.edit_1.tmp.mp4");
        std::fs::write(&clip, b"original").unwrap();
        std::fs::write(&tmp, b"edited").unwrap();

        // Another program reads the clip without allowing it to be replaced
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&clip)
            .unwrap();
        let saved = commit_export(&tmp, &clip, 2).unwrap();
        assert_eq!(saved, dir.path().join("Clip_a_edited.mp4"));
        assert_eq!(std::fs::read(&saved).unwrap(), b"edited");
        drop(lock);
        assert_eq!(std::fs::read(&clip).unwrap(), b"original");

        std::fs::write(&tmp, b"edited again").unwrap();
        assert_eq!(commit_export(&tmp, &clip, 2).unwrap(), clip);
        assert_eq!(std::fs::read(&clip).unwrap(), b"edited again");
    }

    #[test]
    fn test_only_clip_files_can_be_deleted_or_copied() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["Clip_a.mp4", "notes.txt"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let check = |name: &str| {
            validate_clip_path(&dir.path().join(name).to_string_lossy(), dir.path(), true)
        };
        assert!(check("Clip_a.mp4").is_ok());
        assert!(check("notes.txt").is_err());
    }

    #[test]
    fn test_validate_export_paths_blocks_output_outside_clip_folder() {
        let base = tempfile::tempdir().unwrap();
        let clips = base.path().join("clips");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let input = clips.join("in.mp4");
        let ok_out = clips.join("out.mp4");
        let bad_out = outside.join("evil.mp4");
        let bad_ext = clips.join("notes.txt");
        std::fs::write(&input, b"mp4").unwrap();

        let (valid_in, valid_out) = validate_export_paths(
            &input.to_string_lossy(),
            &ok_out.to_string_lossy(),
            &clips,
        )
        .unwrap();
        assert!(!valid_in.to_string_lossy().starts_with(r"\\?\"));
        assert!(!valid_out.to_string_lossy().starts_with(r"\\?\"));
        assert!(validate_export_paths(
            &input.to_string_lossy(),
            &bad_out.to_string_lossy(),
            &clips
        )
        .is_err());
        assert!(validate_export_paths(
            &input.to_string_lossy(),
            &bad_ext.to_string_lossy(),
            &clips
        )
        .is_err());
    }
}

fn register_pending_remux(
    path: &Path,
    pending_id: Option<String>,
    seeded_clip: Option<ClipInfo>,
) -> Arc<PendingRemux> {
    let entry = Arc::new(PendingRemux {
        pending_id,
        cancel: AtomicBool::new(false),
        done: (Mutex::new(false), Condvar::new()),
        seeded_clip,
    });
    pending_remux_map()
        .lock()
        .unwrap()
        .insert(normalize_clip_key(path), Arc::clone(&entry));
    entry
}

fn pending_remux_seeded_map() -> HashMap<String, Option<ClipInfo>> {
    pending_remux_map()
        .lock()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.seeded_clip.clone()))
        .collect()
}

fn finish_pending_remux(path: &Path, entry: &Arc<PendingRemux>) {
    let key = normalize_clip_key(path);
    {
        let mut map = pending_remux_map().lock().unwrap();
        if map.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, entry)) {
            map.remove(&key);
        }
    }
    let (lock, cvar) = &entry.done;
    let mut done = lock.lock().unwrap();
    *done = true;
    cvar.notify_all();
}

struct PendingRemuxGuard {
    path: PathBuf,
    entry: Arc<PendingRemux>,
}

impl Drop for PendingRemuxGuard {
    fn drop(&mut self) {
        finish_pending_remux(&self.path, &self.entry);
    }
}

pub fn wait_for_pending_remux(path: &Path) {
    let maybe = pending_remux_map()
        .lock()
        .unwrap()
        .get(&normalize_clip_key(path))
        .cloned();
    if let Some(entry) = maybe {
        let (lock, cvar) = &entry.done;
        let mut done = lock.lock().unwrap();
        while !*done {
            done = cvar.wait(done).unwrap();
        }
    }
}

fn cancel_and_wait_pending_remux(path: &Path) {
    let maybe = pending_remux_map()
        .lock()
        .unwrap()
        .get(&normalize_clip_key(path))
        .cloned();
    if let Some(entry) = maybe {
        entry.cancel.store(true, Ordering::Release);
        let (lock, cvar) = &entry.done;
        let mut done = lock.lock().unwrap();
        while !*done {
            done = cvar.wait(done).unwrap();
        }
    }
}

/// Cancels any active Stage 2 background remuxes and waits briefly for cleanup before app exit.
pub fn drain_pending_remuxes_on_exit() {
    let entries: Vec<Arc<PendingRemux>> = pending_remux_map()
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    if entries.is_empty() {
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    for entry in &entries {
        entry.cancel.store(true, Ordering::Release);
    }
    for entry in entries {
        let (lock, cvar) = &entry.done;
        let mut done = lock.lock().unwrap();
        while !*done {
            let now = std::time::Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, timeout) = cvar.wait_timeout(done, deadline - now).unwrap();
            done = guard;
            if timeout.timed_out() {
                return;
            }
        }
    }
}

static PENDING_CLIP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_pending_clip_id() -> String {
    let seq = PENDING_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("pending-{seq}")
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipSavingPayload {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipSavedPayload {
    pub id: String,
    pub path: String,
    pub clip: Option<ClipInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipThumbnailReadyPayload {
    pub id: String,
    pub path: String,
    pub thumbnail_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipSaveFailedPayload {
    pub id: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenQuickEditorPayload {
    pub path: String,
    pub pending_id: Option<String>,
    pub is_pending: bool,
    pub clip: Option<ClipInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipReadyPayload {
    pub pending_id: Option<String>,
    pub path: String,
    pub clip: Option<ClipInfo>,
}

#[derive(Debug, Clone)]
pub struct ReadyPrebake {
    pub signature: String,
    pub input_path: PathBuf,
    pub temp_path: PathBuf,
    pub result: ExportResult,
}

pub struct InFlightPrebake {
    pub id: u64,
    pub signature: String,
    pub input_path: PathBuf,
    pub temp_path: PathBuf,
    pub cancel: Arc<AtomicBool>,
    pub progress_bits: Arc<AtomicU32>,
    pub emit_progress: Arc<AtomicBool>,
    pub done_rx: tokio::sync::watch::Receiver<Option<Result<ExportResult, String>>>,
}

#[derive(Default)]
pub struct PrebakeSlot {
    pub ready: Option<ReadyPrebake>,
    pub in_flight: Option<InFlightPrebake>,
    /// Pre-bakes an export is waiting for, as (id, cancel flag). `clear` leaves them alone, so
    /// opening another clip never kills an export in progress.
    adopted: Vec<(u64, Arc<AtomicBool>)>,
}

impl PrebakeSlot {
    fn adopt_in_flight(&mut self) -> Option<InFlightPrebake> {
        let inflight = self.in_flight.take()?;
        self.adopted.push((inflight.id, Arc::clone(&inflight.cancel)));
        Some(inflight)
    }

    /// Removes `id` from the adopted list, telling whether it was there.
    fn release_adopted(&mut self, id: u64) -> bool {
        let before = self.adopted.len();
        self.adopted.retain(|(other, _)| *other != id);
        self.adopted.len() != before
    }

    pub fn clear(&mut self) {
        if let Some(inflight) = self.in_flight.take() {
            inflight.cancel.store(true, Ordering::SeqCst);
        }
        if let Some(ready) = self.ready.take() {
            let _ = std::fs::remove_file(ready.temp_path);
        }
    }
}

pub struct AppState {
    pub settings: Mutex<AppSettings>,
    pub capture: Mutex<CaptureEngine>,
    pub latest_clip_path: Mutex<Option<String>>,
    pub export_cancel: Arc<AtomicBool>,
    pub hotkey_capture_gen: Arc<AtomicU64>,
    pub prebake: Arc<Mutex<PrebakeSlot>>,
    /// Problem the user must know about (hotkey not registered, buffer not started). Stored so the
    /// window can fetch it even when it happened before the frontend was listening.
    pub app_notice: Mutex<Option<String>>,
}

/// Stores the current app notice (or clears it with `None`) and tells the window about changes.
pub fn set_app_notice(app: &AppHandle, notice: Option<String>) {
    let state = app.state::<AppState>();
    let mut current = state.app_notice.lock().unwrap();
    if *current != notice {
        *current = notice.clone();
        drop(current);
        let _ = app.emit("app-notice", notice);
    }
}

#[tauri::command]
pub fn get_app_notice(state: State<'_, AppState>) -> Option<String> {
    state.app_notice.lock().unwrap().clone()
}

/// Memory installed in this PC, in decimal MB (0 when unknown).
#[tauri::command]
pub fn get_total_ram_mb() -> f64 {
    crate::capture::total_ram_bytes() as f64 / 1_000_000.0
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> AppSettings {
    state.settings.lock().unwrap().clone()
}

#[tauri::command]
pub async fn save_settings(app: AppHandle, settings: AppSettings) -> Result<AppSettings, String> {
    tauri::async_runtime::spawn_blocking(move || save_settings_blocking(&app, settings))
        .await
        .map_err(|e| e.to_string())?
}

fn save_settings_blocking(app: &AppHandle, settings: AppSettings) -> Result<AppSettings, String> {
    static SAVE_LOCK: Mutex<()> = Mutex::new(());
    let _serialized = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state = app.state::<AppState>();
    let clean = settings.sanitized();
    clean.save_default().map_err(|e| e.to_string())?;
    let _ = clean.ensure_clip_folder();

    let mut guard = state.settings.lock().unwrap();
    let restart_capture = guard.width != clean.width
        || guard.height != clean.height
        || guard.fps != clean.fps
        || guard.video_quality != clean.video_quality
        || guard.bitrate_kbps != clean.bitrate_kbps
        || guard.mic_enabled != clean.mic_enabled
        || guard.mic_device_id != clean.mic_device_id
        || guard.capture_cursor != clean.capture_cursor
        || guard.capture_source != clean.capture_source
        || guard.capture_monitor != clean.capture_monitor
        || guard.replay_buffer_secs != clean.replay_buffer_secs;
    let previous = std::mem::replace(&mut *guard, clean.clone());
    drop(guard);

    if !clean.has_capture_bind() {
        let mut cap = state.capture.lock().unwrap();
        if cap.status().state != crate::capture::CaptureState::Idle {
            cap.stop();
        }
    } else if restart_capture {
        let mut cap = state.capture.lock().unwrap();
        let was_running = cap.status().state != crate::capture::CaptureState::Idle;
        if was_running {
            cap.stop();
            if let Err(e) = cap.start_buffering(&clean) {
                eprintln!("[QuickClipping] Buffer restart failed: {e}");
            }
        }
    }
    finish_interrupted_recording_in_background(app, &state, previous);

    let _ = crate::register_hotkeys(app, &clean);
    crate::config::sync_windows_startup_entry(clean.launch_on_startup);
    Ok(clean)
}

#[tauri::command]
pub async fn set_hotkeys_paused(app: AppHandle, paused: bool) -> Result<(), String> {
    if paused {
        use tauri_plugin_global_shortcut::GlobalShortcutExt;
        let _ = app.global_shortcut().unregister_all();
        return Ok(());
    }
    register_current_hotkeys(app).await
}

/// Registers the saved hotkeys from a worker thread. `register_hotkeys` holds a lock while it waits
/// for the main thread, so it must never run on the main thread once the app is up.
async fn register_current_hotkeys(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let settings = app.state::<AppState>().settings.lock().unwrap().clone();
        let _ = crate::register_hotkeys(&app, &settings);
    })
    .await
    .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyCaptureUpdate {
    pub preview: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyCaptureDone {
    pub value: Option<String>,
    pub cancelled: bool,
}

fn vk_is_down(vk: i32) -> bool {
    unsafe { (windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(vk) as u16) & 0x8000 != 0 }
}

fn poll_main_vk_name() -> Option<&'static str> {
    // Letters A..Z
    const LETTERS: [&str; 26] = [
        "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M",
        "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
    ];
    for (i, name) in LETTERS.iter().enumerate() {
        if vk_is_down(0x41 + i as i32) {
            return Some(name);
        }
    }
    // Top-row digits 0..9
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    for (i, name) in DIGITS.iter().enumerate() {
        if vk_is_down(0x30 + i as i32) {
            return Some(name);
        }
    }
    // Function keys F1..F24
    const FKEYS: [&str; 24] = [
        "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
        "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
    ];
    for (i, name) in FKEYS.iter().enumerate() {
        if vk_is_down(0x70 + i as i32) {
            return Some(name);
        }
    }
    // Numpad 0..9
    const NUMPAD: [&str; 10] = [
        "Numpad0", "Numpad1", "Numpad2", "Numpad3", "Numpad4",
        "Numpad5", "Numpad6", "Numpad7", "Numpad8", "Numpad9",
    ];
    for (i, name) in NUMPAD.iter().enumerate() {
        if vk_is_down(0x60 + i as i32) {
            return Some(name);
        }
    }
    // Common navigation & editing keys
    const SPECIALS: [(i32, &str); 21] = [
        (0x20, "Space"),
        (0x09, "Tab"),
        (0x0D, "Enter"),
        (0x26, "ArrowUp"),
        (0x28, "ArrowDown"),
        (0x25, "ArrowLeft"),
        (0x27, "ArrowRight"),
        (0x24, "Home"),
        (0x23, "End"),
        (0x21, "PageUp"),
        (0x22, "PageDown"),
        (0x2D, "Insert"),
        (0xC0, "`"),
        (0xBD, "-"),
        (0xBB, "="),
        (0xDB, "["),
        (0xDD, "]"),
        (0xBA, ";"),
        (0xDE, "'"),
        (0xBC, ","),
        (0xBE, "."),
    ];
    for (vk, name) in SPECIALS {
        if vk_is_down(vk) {
            return Some(name);
        }
    }
    None
}

/// Native Win32 hotkey capture using `GetAsyncKeyState`, completely immune to WebView2 browser
/// accelerators (such as `Alt+F`, `Alt+E`, `Ctrl+W`, `F5`) and OS menu focus quirks.
#[tauri::command]
pub fn start_hotkey_capture(
    app: AppHandle,
    state: State<'_, AppState>,
    allow_solo_modifier: bool,
) -> Result<(), String> {
    {
        use tauri_plugin_global_shortcut::GlobalShortcutExt;
        let _ = app.global_shortcut().unregister_all();
    }

    let gen_arc = state.hotkey_capture_gen.clone();
    let my_gen = gen_arc.fetch_add(1, Ordering::SeqCst) + 1;
    let app_clone = app.clone();

    std::thread::spawn(move || {
        let mut captured_combo: Option<String> = None;
        let mut solo_mod: Option<&'static str> = None;
        let mut last_preview = String::new();
        let mut saw_any_key = false;

        // Wait briefly if any key was already held at click time
        while gen_arc.load(Ordering::SeqCst) == my_gen {
            if vk_is_down(0x1B) {
                // Escape -> cancel
                let _ = app_clone.emit(
                    "hotkey-capture-done",
                    HotkeyCaptureDone {
                        value: None,
                        cancelled: true,
                    },
                );
                break;
            }

            let ctrl = vk_is_down(0x11);
            let alt = vk_is_down(0x12);
            let shift = vk_is_down(0x10);
            let win = vk_is_down(0x5B) || vk_is_down(0x5C);

            let mut mods: Vec<&'static str> = Vec::with_capacity(4);
            if ctrl {
                mods.push("Ctrl");
            }
            if alt {
                mods.push("Alt");
            }
            if shift {
                mods.push("Shift");
            }
            if win {
                mods.push("Super");
            }

            // Backspace / Delete without modifiers -> clear bind
            if mods.is_empty() && (vk_is_down(0x08) || vk_is_down(0x2E)) {
                let _ = app_clone.emit(
                    "hotkey-capture-done",
                    HotkeyCaptureDone {
                        value: Some(String::new()),
                        cancelled: false,
                    },
                );
                break;
            }

            let main_key = poll_main_vk_name();

            if let Some(mk) = main_key {
                saw_any_key = true;
                solo_mod = None;
                let combo = if mods.is_empty() {
                    mk.to_string()
                } else {
                    format!("{}+{}", mods.join("+"), mk)
                };
                if captured_combo.as_deref() != Some(combo.as_str()) {
                    captured_combo = Some(combo.clone());
                }
                if last_preview != combo {
                    last_preview = combo.clone();
                    let _ = app_clone.emit(
                        "hotkey-capture-update",
                        HotkeyCaptureUpdate { preview: combo },
                    );
                }
            } else if !mods.is_empty() {
                saw_any_key = true;
                if captured_combo.is_none() {
                    if allow_solo_modifier && mods.len() == 1 {
                        solo_mod = Some(mods[0]);
                    } else {
                        solo_mod = None;
                    }
                    let preview = if allow_solo_modifier && mods.len() == 1 {
                        mods[0].to_string()
                    } else {
                        format!("{} + ...", mods.join(" + "))
                    };
                    if last_preview != preview {
                        last_preview = preview.clone();
                        let _ = app_clone.emit(
                            "hotkey-capture-update",
                            HotkeyCaptureUpdate { preview },
                        );
                    }
                }
            } else if saw_any_key {
                // All keys have been released!
                if let Some(combo) = captured_combo.take() {
                    let _ = app_clone.emit(
                        "hotkey-capture-done",
                        HotkeyCaptureDone {
                            value: Some(combo),
                            cancelled: false,
                        },
                    );
                    break;
                } else if allow_solo_modifier {
                    if let Some(m) = solo_mod.take() {
                        let _ = app_clone.emit(
                            "hotkey-capture-done",
                            HotkeyCaptureDone {
                                value: Some(m.to_string()),
                                cancelled: false,
                            },
                        );
                        break;
                    }
                }
                // Released modifier(s) without pressing a main key -> keep listening for a valid bind
                saw_any_key = false;
                if !last_preview.is_empty() {
                    last_preview.clear();
                    let _ = app_clone.emit(
                        "hotkey-capture-update",
                        HotkeyCaptureUpdate {
                            preview: String::new(),
                        },
                    );
                }
            }

            std::thread::sleep(std::time::Duration::from_millis(12));
        }

        // Re-register global hotkeys only if no newer capture session took over
        if gen_arc.load(Ordering::SeqCst) == my_gen {
            let st = app_clone.state::<AppState>();
            let settings = st.settings.lock().unwrap().clone();
            let _ = crate::register_hotkeys(&app_clone, &settings);
        }
    });

    Ok(())
}

#[tauri::command]
pub async fn stop_hotkey_capture(app: AppHandle) -> Result<(), String> {
    app.state::<AppState>()
        .hotkey_capture_gen
        .fetch_add(1, Ordering::SeqCst);
    register_current_hotkeys(app).await
}

#[tauri::command]
pub async fn get_capture_status(app: AppHandle) -> Result<CaptureStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let status = {
            let mut cap = state.capture.lock().unwrap();
            cap.check_session_alive();
            cap.status()
        };
        let settings = state.settings.lock().unwrap().clone();
        finish_interrupted_recording_in_background(&app, &state, settings);
        status
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn start_buffering(app: AppHandle) -> Result<CaptureStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let settings = state.settings.lock().unwrap().clone();
        if !settings.has_capture_bind() {
            return Err("No hotkey bound. Set a hotkey in Settings first.".to_string());
        }
        let mut cap = state.capture.lock().unwrap();
        cap.start_buffering(&settings).map_err(|e| e.to_string())?;
        Ok(cap.status())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn stop_capture(app: AppHandle) -> Result<CaptureStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let status = {
            let mut cap = state.capture.lock().unwrap();
            cap.stop();
            cap.status()
        };
        let settings = state.settings.lock().unwrap().clone();
        finish_interrupted_recording_in_background(&app, &state, settings);
        Ok(status)
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn spawn_prewarm_clip_cache(clip_path: PathBuf, clip_folder: PathBuf) {
    std::thread::spawn(move || {
        let _permit = PrewarmPermit::acquire();
        prewarm_clip_cache(&clip_path, &clip_folder, ffprobe_exe(), ffmpeg_exe());
    });
}

pub fn spawn_prewarm_clip_cache_with_event(
    app: AppHandle,
    clip_path: PathBuf,
    clip_folder: PathBuf,
) {
    std::thread::spawn(move || {
        let _permit = PrewarmPermit::acquire();
        let clip_path_str = clip_path.to_string_lossy().to_string();
        prewarm_clip_cache_with_thumb_cb(
            &clip_path,
            &clip_folder,
            ffprobe_exe(),
            ffmpeg_exe(),
            |clip_id, thumb_path| {
                let _ = app.emit(
                    "clip-thumbnail-ready",
                    ClipThumbnailReadyPayload {
                        id: clip_id.to_string(),
                        path: clip_path_str.clone(),
                        thumbnail_path: thumb_path.to_string_lossy().to_string(),
                    },
                );
            },
        );
    });
}

pub fn toggle_manual_recording_inner(
    app: &AppHandle,
    state: &AppState,
) -> Result<CaptureStatus, String> {
    let settings = state.settings.lock().unwrap().clone();
    let (prepared_stop, status_after_start) = {
        let mut cap = state.capture.lock().unwrap();
        if cap.status().state == crate::capture::CaptureState::Recording {
            (Some(cap.prepare_stop_manual_recording().map_err(|e| e.to_string())?), None)
        } else {
            cap.start_manual_recording(&settings)
                .map_err(|e| e.to_string())?;
            (None, Some(cap.status()))
        }
    };

    if let Some(status) = status_after_start {
        return Ok(status);
    }

    finish_recording(app, state, prepared_stop.unwrap(), &settings)?;
    Ok(state.capture.lock().unwrap().status())
}

/// Recordings being muxed right now; app exit waits for them.
static FINISHING_RECORDINGS: AtomicU32 = AtomicU32::new(0);

struct FinishingGuard;

impl FinishingGuard {
    fn new() -> Self {
        FINISHING_RECORDINGS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for FinishingGuard {
    fn drop(&mut self) {
        FINISHING_RECORDINGS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Saves the manual recording that was running when capture stopped, if there was one.
fn finish_interrupted_recording_in_background(
    app: &AppHandle,
    state: &AppState,
    settings: AppSettings,
) {
    let Some(prepared) = state.capture.lock().unwrap().take_interrupted_recording() else {
        return;
    };
    let guard = FinishingGuard::new();
    let app = app.clone();
    std::thread::spawn(move || {
        let _guard = guard;
        let _ = finish_recording(&app, &app.state::<AppState>(), prepared, &settings);
    });
}

/// Called on exit, after capture stopped: saves an interrupted recording and waits for any clip
/// or recording that is still being written.
pub fn finish_saves_on_exit(app: &AppHandle) {
    let state = app.state::<AppState>();
    let interrupted = state.capture.lock().unwrap().take_interrupted_recording();
    if let Some(prepared) = interrupted {
        let settings = state.settings.lock().unwrap().clone();
        let _ = finish_recording(app, &state, prepared, &settings);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline
        && (FINISHING_RECORDINGS.load(Ordering::SeqCst) > 0
            || active_save_slot().lock().unwrap().is_some())
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn finish_recording(
    app: &AppHandle,
    state: &AppState,
    prepared: crate::capture::PreparedManualStop,
    settings: &AppSettings,
) -> Result<(), String> {
    let _finishing = FinishingGuard::new();
    let pending_id = next_pending_clip_id();
    emit_clip_saving(app, &pending_id, "Saving recording...");
    let mut results = prepared.finish().into_iter();
    let main = match results.next() {
        Some(result) => publish_finished(app, settings, pending_id, result),
        None => Ok(String::new()),
    };
    if let Ok(path) = &main {
        *state.latest_clip_path.lock().unwrap() = Some(path.clone());
    }
    // Recordings of the other monitors
    for result in results {
        let _ = publish_finished(app, settings, next_pending_clip_id(), result);
    }
    main.map(|_| ())
}

#[tauri::command]
pub async fn toggle_manual_recording(app: AppHandle) -> Result<CaptureStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        toggle_manual_recording_inner(&app, &app.state::<AppState>())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_instant_clip(app: AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        trigger_save_clip(&app, &app.state::<AppState>())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Saves the clips of the other monitors while the main one is written.
fn save_extra_clips(
    app: &AppHandle,
    settings: &AppSettings,
    clips: Vec<crate::capture::PreparedInstantClip>,
) {
    for clip in clips {
        let pending_id = next_pending_clip_id();
        emit_clip_saving(app, &pending_id, "Saving clip...");
        let guard = FinishingGuard::new();
        let (app, settings) = (app.clone(), settings.clone());
        std::thread::spawn(move || {
            let _guard = guard;
            let size = clip.size;
            let result = clip.finish().map(|res| (res, size));
            let _ = publish_finished(&app, &settings, pending_id, result);
        });
    }
}

fn emit_clip_saving(app: &AppHandle, id: &str, label: &str) {
    let _ = app.emit(
        "clip-saving",
        ClipSavingPayload {
            id: id.to_string(),
            label: label.to_string(),
        },
    );
}

/// Tells the window that a clip is ready or why it failed. Returns its path.
fn publish_finished(
    app: &AppHandle,
    settings: &AppSettings,
    pending_id: String,
    result: Result<crate::capture::FinishedRecording, crate::capture::CaptureError>,
) -> Result<String, String> {
    match result {
        Ok((res, (width, height))) => {
            let path_str = res.output_path.to_string_lossy().to_string();
            let clip_folder = PathBuf::from(&settings.clip_folder);
            let clip = seed_clip_info_fast(
                &res.output_path,
                &clip_folder,
                res.duration_secs,
                width,
                height,
                settings.fps as f64,
                res.audio_track_labels,
            );
            let _ = app.emit(
                "clip-saved",
                ClipSavedPayload {
                    id: pending_id,
                    path: path_str.clone(),
                    clip,
                },
            );
            spawn_prewarm_clip_cache_with_event(app.clone(), res.output_path, clip_folder);
            Ok(path_str)
        }
        Err(e) => {
            let error = e.to_string();
            let _ = app.emit(
                "clip-save-failed",
                ClipSaveFailedPayload {
                    id: pending_id,
                    error: error.clone(),
                },
            );
            Err(error)
        }
    }
}

pub fn trigger_save_clip(app: &AppHandle, state: &AppState) -> Result<String, String> {
    let settings = state.settings.lock().unwrap().clone();
    let pending_id = next_pending_clip_id();

    // Hold state.capture only for the microsecond zero-copy Arc snapshot, then release immediately
    // so status polling, hotkeys, and UI commands never stall during FFmpeg remux.
    let (is_active, prepared) = {
        let mut cap = state.capture.lock().unwrap();
        cap.check_session_alive();
        let is_active = cap.status().state != crate::capture::CaptureState::Idle;
        if is_active {
            let _ = app.emit(
                "clip-saving",
                ClipSavingPayload {
                    id: pending_id.clone(),
                    label: "Saving clip...".to_string(),
                },
            );
        }
        (is_active, cap.prepare_instant_clips(&settings))
    };
    finish_interrupted_recording_in_background(app, state, settings.clone());

    let prepared = match prepared {
        Ok(mut clips) => {
            let extra = clips.split_off(1);
            save_extra_clips(app, &settings, extra);
            clips.remove(0)
        }
        Err(e) => {
            let err = if is_active {
                e.to_string()
            } else {
                "The buffer is off. Start it to save clips.".to_string()
            };
            let _ = app.emit(
                "clip-save-failed",
                ClipSaveFailedPayload {
                    id: pending_id,
                    error: err.clone(),
                },
            );
            return Err(err);
        }
    };

    let mut settings = settings;
    (settings.width, settings.height) = prepared.size;

    // Publish the reserved ClipInfo immediately (<1 ms from RAM snapshot, before any HDD write)
    // so pressing "Open clip to Editor" opens a live reserved editor with exact duration and audio tracks.
    let pending_path_str = prepared.output_path.to_string_lossy().to_string();
    let pending_file_name = prepared
        .output_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "Saving clip...".to_string());
    let pending_audio_labels: Vec<String> = prepared.audio_track_labels.clone();
    let pending_clip_info = ClipInfo {
        id: pending_id.clone(),
        path: pending_path_str.clone(),
        file_name: pending_file_name,
        created_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
        size_bytes: 0,
        duration_secs: prepared.duration_secs.max(0.5),
        width: settings.width,
        height: settings.height,
        fps: settings.fps as f64,
        thumbnail_path: None,
        audio_tracks: pending_audio_labels
            .iter()
            .enumerate()
            .map(|(idx, label)| crate::media::library::AudioTrackInfo {
                track_index: idx,
                label: label.clone(),
                preview_path: None,
            })
            .collect(),
    };
    let active_save_guard = ActiveSaveGuard::set(pending_id.clone(), pending_clip_info);

    // Zero-copy NVENC mode always uses a single fast FFmpeg mux (-c:v copy + AAC on audible tracks).
    // Legacy FFmpeg fallback keeps two-stage instant flush when editor isn't auto-opening.
    let use_two_stage = !settings.auto_open_editor && prepared.supports_two_stage();
    let res = if use_two_stage {
        match prepared.flush_raw_instant() {
            Ok(r) => r,
            Err(e) => {
                let err = e.to_string();
                let _ = app.emit(
                    "clip-save-failed",
                    ClipSaveFailedPayload {
                        id: pending_id,
                        error: err.clone(),
                    },
                );
                return Err(err);
            }
        }
    } else {
        let output_path = prepared.output_path.clone();
        let clip_folder = PathBuf::from(&settings.clip_folder);
        let res = match prepared.finish() {
            Ok(r) => r,
            Err(e) => {
                let err = e.to_string();
                let _ = app.emit(
                    "clip-save-failed",
                    ClipSaveFailedPayload {
                        id: pending_id,
                        error: err.clone(),
                    },
                );
                return Err(err);
            }
        };
        let clip_info = seed_clip_info_fast(
            &res.output_path,
            &clip_folder,
            res.duration_secs,
            settings.width,
            settings.height,
            settings.fps as f64,
            res.audio_track_labels,
        );
        let path_str = output_path.to_string_lossy().to_string();
        *state.latest_clip_path.lock().unwrap() = Some(path_str.clone());
        drop(active_save_guard);
        let _ = app.emit(
            "clip-saved",
            ClipSavedPayload {
                id: pending_id.clone(),
                path: path_str.clone(),
                clip: clip_info.clone(),
            },
        );
        let _ = app.emit(
            "clip-ready",
            ClipReadyPayload {
                pending_id: Some(pending_id),
                path: path_str.clone(),
                clip: clip_info,
            },
        );
        let _ = app.emit("clips-changed", &path_str);
        spawn_prewarm_clip_cache_with_event(app.clone(), output_path, clip_folder);
        if settings.auto_open_editor {
            open_editor_for_clip(app, &path_str);
        }
        return Ok(path_str);
    };

    let clip_folder = PathBuf::from(&settings.clip_folder);
    let audio_track_labels_bg = res.audio_track_labels.clone();
    let duration_secs_bg = res.duration_secs;
    let width_bg = settings.width;
    let height_bg = settings.height;
    let fps_bg = settings.fps as f64;
    let clip_info = seed_clip_info_fast(
        &res.output_path,
        &clip_folder,
        res.duration_secs,
        settings.width,
        settings.height,
        settings.fps as f64,
        res.audio_track_labels,
    );

    let remux_path = res.output_path.clone();
    let pending_entry =
        register_pending_remux(&remux_path, Some(pending_id.clone()), clip_info.clone());

    let path_str = res.output_path.to_string_lossy().to_string();
    *state.latest_clip_path.lock().unwrap() = Some(path_str.clone());
    // Clear active save only after PENDING_REMUXES is registered so the hotkey never sees a gap.
    drop(active_save_guard);
    let _ = app.emit(
        "clip-saved",
        ClipSavedPayload {
            id: pending_id.clone(),
            path: path_str.clone(),
            clip: clip_info,
        },
    );

    let app_bg = app.clone();
    let pending_id_bg = pending_id.clone();
    std::thread::spawn(move || {
        let guard = PendingRemuxGuard {
            path: remux_path.clone(),
            entry: pending_entry,
        };
        let remux_res = prepared.remux_in_background_from_ram(&guard.entry.cancel);
        let cancelled = guard.entry.cancel.load(Ordering::Acquire);
        if let Err(ref e) = remux_res {
            eprintln!(
                "[QuickClipping] Background remux failed for {}: {e}",
                remux_path.display()
            );
        }
        drop(guard);

        let remux_ok = matches!(remux_res, Ok(true));
        let should_prewarm = !cancelled && remux_path.exists() && remux_ok;
        if should_prewarm {
            let clip_path_str = remux_path.to_string_lossy().to_string();
            let ready_clip = seed_clip_info_fast(
                &remux_path,
                &clip_folder,
                duration_secs_bg,
                width_bg,
                height_bg,
                fps_bg,
                audio_track_labels_bg,
            );
            let _ = app_bg.emit(
                "clip-ready",
                ClipReadyPayload {
                    pending_id: Some(pending_id_bg),
                    path: clip_path_str.clone(),
                    clip: ready_clip,
                },
            );
            let _ = app_bg.emit("clips-changed", &clip_path_str);
            let _permit = PrewarmPermit::acquire();
            prewarm_clip_cache_with_thumb_cb(
                &remux_path,
                &clip_folder,
                ffprobe_exe(),
                ffmpeg_exe(),
                |clip_id, thumb_path| {
                    let _ = app_bg.emit(
                        "clip-thumbnail-ready",
                        ClipThumbnailReadyPayload {
                            id: clip_id.to_string(),
                            path: clip_path_str.clone(),
                            thumbnail_path: thumb_path.to_string_lossy().to_string(),
                        },
                    );
                },
            );
        } else {
            let reason = if cancelled || !remux_path.exists() {
                "Clip was deleted while saving.".to_string()
            } else if let Err(ref e) = remux_res {
                e.to_string()
            } else {
                "Clip save was cancelled.".to_string()
            };
            let _ = app_bg.emit(
                "clip-save-failed",
                ClipSaveFailedPayload {
                    id: pending_id_bg,
                    error: reason,
                },
            );
        }
    });

    Ok(path_str)
}

pub fn find_most_recent_clip_path(clip_folder: &Path) -> Option<String> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(clip_folder).ok()?.flatten() {
        let path = entry.path();
        if !is_valid_clip_file(&path) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
            best = Some((modified, path));
        }
    }
    best.map(|(_, p)| p.to_string_lossy().to_string())
}

pub fn open_editor_for_clip(app: &AppHandle, clip_path: &str) {
    focus_main_window(app);
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.emit(
            "open-quick-editor",
            OpenQuickEditorPayload {
                path: clip_path.to_string(),
                pending_id: None,
                is_pending: false,
                clip: None,
            },
        );
    }
}

/// Immediately opens the editor for the active in-flight save (reserved state with exact
/// duration and audio tracks from RAM), a clip still finishing Stage 2 remux, or the latest
/// ready clip on disk — never blocking the hotkey thread waiting for the HDD.
pub fn open_editor_for_latest_or_pending(app: &AppHandle, state: &AppState) {
    if let Some((pending_id, pending_clip)) = active_save_slot().lock().unwrap().clone() {
        focus_main_window(app);
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.emit(
                "open-quick-editor",
                OpenQuickEditorPayload {
                    path: pending_clip.path.clone(),
                    pending_id: Some(pending_id),
                    is_pending: true,
                    clip: Some(pending_clip),
                },
            );
        }
        return;
    }

    let cached_latest = state
        .latest_clip_path
        .lock()
        .unwrap()
        .clone()
        .filter(|p| Path::new(p).is_file());
    let latest = cached_latest.or_else(|| {
        let folder = state.settings.lock().unwrap().clip_folder.clone();
        find_most_recent_clip_path(Path::new(&folder))
    });
    let Some(path) = latest else {
        return;
    };

    let pending_entry = pending_remux_map()
        .lock()
        .unwrap()
        .get(&normalize_clip_key(Path::new(&path)))
        .cloned();
    if let Some(entry) = pending_entry {
        focus_main_window(app);
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.emit(
                "open-quick-editor",
                OpenQuickEditorPayload {
                    path,
                    pending_id: entry.pending_id.clone(),
                    is_pending: true,
                    clip: entry.seeded_clip.clone(),
                },
            );
        }
        return;
    }

    open_editor_for_clip(app, &path);
}

#[tauri::command]
pub fn open_quick_editor_window(app: AppHandle, clip_path: String) {
    open_editor_for_clip(&app, &clip_path);
}

/// A folder full of clips never seen before shows its newest ones after this long. The older ones
/// and the missing pictures follow in the background.
const LIST_BUDGET: ScanBudget = ScanBudget {
    thumbnails: std::time::Duration::from_millis(500),
    total: std::time::Duration::from_millis(1200),
};

#[tauri::command]
pub async fn list_clips(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<ClipInfo>, String> {
    static FILLING: AtomicBool = AtomicBool::new(false);
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    let pending = pending_remux_seeded_map();
    tokio::task::spawn_blocking(move || {
        let lacks_picture = |c: &ClipInfo, pending: &HashMap<String, Option<ClipInfo>>| {
            c.thumbnail_path.is_none() && !pending.values().flatten().any(|p| p.path == c.path)
        };
        let scan = move |folder: &Path, pending: &HashMap<String, Option<ClipInfo>>, budget| {
            scan_clip_folder_with_pending(folder, ffprobe_exe(), ffmpeg_exe(), pending, budget)
        };
        let ClipScan { clips, complete } = scan(&clip_folder, &pending, LIST_BUDGET)?;
        let mut missing: Vec<ClipInfo> =
            clips.iter().filter(|c| lacks_picture(c, &pending)).cloned().collect();
        if (!complete || !missing.is_empty()) && !FILLING.swap(true, Ordering::SeqCst) {
            std::thread::spawn(move || {
                if !complete {
                    let rest = ScanBudget {
                        thumbnails: std::time::Duration::ZERO,
                        ..ScanBudget::UNLIMITED
                    };
                    if let Ok(all) = scan(&clip_folder, &pending, rest) {
                        missing = all.clips;
                        missing.retain(|c| lacks_picture(c, &pending));
                    }
                    let _ = app.emit("clips-changed", "");
                }
                // Let the page receive the list before pictures for it arrive
                std::thread::sleep(std::time::Duration::from_millis(300));
                crate::media::library::fill_thumbnails(&missing, &clip_folder, ffmpeg_exe(), |clip, thumb| {
                    let _ = app.emit(
                        "clip-thumbnail-ready",
                        serde_json::json!({
                            "id": clip.id,
                            "path": clip.path,
                            "thumbnailPath": thumb.to_string_lossy(),
                        }),
                    );
                });
                FILLING.store(false, Ordering::SeqCst);
            });
        }
        Ok::<_, crate::media::library::LibraryError>(clips)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn prepare_audio_previews(
    state: State<'_, AppState>,
    clip_path: String,
    clip_id: String,
    track_count: usize,
) -> Result<Vec<String>, String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    let cache_dir = cache_dir_for_clips(&clip_folder);
    let safe_track_count = track_count.min(16);

    tokio::task::spawn_blocking(move || {
        let validated = validate_path_in_roots(Path::new(&clip_path), &[clip_folder], true)
            .map_err(|e| e.to_string())?;
        wait_for_pending_remux(&validated);
        ensure_preview_audio_tracks(
            &validated,
            &clip_id,
            &cache_dir,
            ffmpeg_exe(),
            safe_track_count,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_timeline_filmstrip(
    state: State<'_, AppState>,
    clip_path: String,
    clip_id: String,
    duration_secs: f64,
    frame_count: Option<u32>,
) -> Result<String, String> {
    let settings = state.settings.lock().unwrap().clone();
    let clip_folder = PathBuf::from(&settings.clip_folder);
    let cache_dir = cache_dir_for_clips(&clip_folder);
    let count = frame_count.unwrap_or(20);

    let path = tokio::task::spawn_blocking(move || {
        let validated = validate_path_in_roots(Path::new(&clip_path), &[clip_folder], true)
            .map_err(|e| e.to_string())?;
        wait_for_pending_remux(&validated);
        ensure_timeline_filmstrip(
            &validated,
            &clip_id,
            &cache_dir,
            ffmpeg_exe(),
            duration_secs,
            count,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;

    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
pub async fn get_timeline_waveform(
    state: State<'_, AppState>,
    clip_path: String,
    clip_id: String,
    track_count: usize,
) -> Result<String, String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    let cache_dir = cache_dir_for_clips(&clip_folder);
    tokio::task::spawn_blocking(move || {
        let validated = validate_path_in_roots(Path::new(&clip_path), &[clip_folder], true)
            .map_err(|e| e.to_string())?;
        wait_for_pending_remux(&validated);
        ensure_timeline_waveform(
            &validated,
            &clip_id,
            &cache_dir,
            ffmpeg_exe(),
            track_count.min(16),
        )
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn preview_compression_plan(
    timeline: EditTimeline,
    audio_tracks: Vec<AudioTrackMix>,
    target_mb: Option<f64>,
    allow_auto_downscale: bool,
    source_width: u32,
    source_height: u32,
    source_fps: f64,
) -> Result<CompressionPlan, String> {
    let kept = resolve_kept_segments(&timeline).map_err(|e| e.to_string())?;
    compute_compression_plan(
        &kept,
        &audio_tracks,
        target_mb,
        allow_auto_downscale,
        source_width,
        source_height,
        source_fps,
        &timeline,
    )
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clear_prebake(state: State<'_, AppState>) {
    state.prebake.lock().unwrap().clear();
}

#[tauri::command]
pub async fn prebake_export(
    app: AppHandle,
    state: State<'_, AppState>,
    mut req: ExportRequest,
    signature: String,
) -> Result<(), String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    let Ok((orig_input, orig_output)) =
        validate_export_paths(&req.input_path, &req.output_path, &clip_folder)
    else {
        return Ok(());
    };
    if normalize_path_key(&orig_input) != normalize_path_key(&orig_output) || !orig_input.exists() {
        return Ok(());
    }
    req.input_path = orig_input.to_string_lossy().to_string();

    let prebake_arc = Arc::clone(&state.prebake);

    let (id, temp_path, cancel_flag, progress_bits, emit_progress, done_tx) = {
        let mut slot = prebake_arc.lock().unwrap();
        if let Some(ref ready) = slot.ready {
            if ready.signature == signature
                && ready.input_path == orig_input
                && is_non_empty_file(&ready.temp_path)
            {
                return Ok(());
            }
        }
        if let Some(ref inflight) = slot.in_flight {
            if inflight.signature == signature && inflight.input_path == orig_input {
                return Ok(());
            }
        }

        slot.clear();

        let ext = orig_output
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4");
        let seq = PENDING_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = unique_temp_path(&orig_output, "prebake", seq, ext);
        let cancel = Arc::new(AtomicBool::new(false));
        let progress_bits = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
        let emit_progress = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::watch::channel(None);

        slot.in_flight = Some(InFlightPrebake {
            id: seq,
            signature: signature.clone(),
            input_path: orig_input.clone(),
            temp_path: tmp.clone(),
            cancel: Arc::clone(&cancel),
            progress_bits: Arc::clone(&progress_bits),
            emit_progress: Arc::clone(&emit_progress),
            done_rx: rx,
        });
        (seq, tmp, cancel, progress_bits, emit_progress, tx)
    };

    req.output_path = temp_path.to_string_lossy().to_string();

    tokio::task::spawn_blocking(move || {
        wait_for_pending_remux(&orig_input);
        let res = execute_export_cancellable_with_priority(
            ffmpeg_exe(),
            &req,
            Arc::clone(&cancel_flag),
            false,
            |p| {
                progress_bits.store(p.to_bits(), Ordering::Relaxed);
                if emit_progress.load(Ordering::Relaxed) {
                    let _ = app.emit("export-progress", p);
                }
            },
        );
        let outcome = match res {
            Ok(mut export_res)
                if !cancel_flag.load(Ordering::SeqCst) && is_non_empty_file(&temp_path) =>
            {
                export_res.output_path = temp_path.to_string_lossy().to_string();
                let mut slot = prebake_arc.lock().unwrap();
                if slot.release_adopted(id) {
                    drop(slot);
                    let _ = done_tx.send(Some(Ok(export_res)));
                    return;
                }
                let still_current = slot
                    .in_flight
                    .as_ref()
                    .map(|f| f.id == id)
                    .unwrap_or(false);
                if still_current {
                    slot.in_flight = None;
                    slot.ready = Some(ReadyPrebake {
                        signature,
                        input_path: orig_input,
                        temp_path: temp_path.clone(),
                        result: export_res.clone(),
                    });
                    Ok(export_res)
                } else {
                    let _ = std::fs::remove_file(&temp_path);
                    Err("superseded".to_string())
                }
            }
            Ok(_) => {
                let _ = std::fs::remove_file(&temp_path);
                let mut slot = prebake_arc.lock().unwrap();
                slot.release_adopted(id);
                if slot.in_flight.as_ref().map(|f| f.id == id).unwrap_or(false) {
                    slot.in_flight = None;
                }
                Err("Export cancelled.".to_string())
            }
            Err(e) => {
                let _ = std::fs::remove_file(&temp_path);
                let mut slot = prebake_arc.lock().unwrap();
                slot.release_adopted(id);
                if slot.in_flight.as_ref().map(|f| f.id == id).unwrap_or(false) {
                    slot.in_flight = None;
                }
                Err(e.to_string())
            }
        };
        let _ = done_tx.send(Some(outcome));
    });

    Ok(())
}

#[tauri::command]
pub async fn export_clip(
    app: AppHandle,
    state: State<'_, AppState>,
    mut req: ExportRequest,
    destination: ExportDestination,
    signature: Option<String>,
) -> Result<ExportResult, String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    let app_clone = app.clone();
    state.export_cancel.store(false, Ordering::SeqCst);
    let cancel_flag = Arc::clone(&state.export_cancel);

    let (orig_input, orig_output) =
        validate_export_paths(&req.input_path, &req.output_path, &clip_folder)?;
    req.input_path = orig_input.to_string_lossy().to_string();
    let delivery = match destination {
        ExportDestination::Replace => Delivery::Replace(orig_output.clone()),
        ExportDestination::Clipboard => {
            Delivery::Share(next_share_path(&clip_folder, &orig_input))
        }
        // The background pre-bake keeps running while the user picks a place
        ExportDestination::SaveAs => Delivery::File(pick_export_path(&app, &orig_input).await?),
    };

    // Fast path: check if an exact matching background pre-bake is ready or in-flight!
    {
        if let Some(ref sig) = signature {
            let mut ready_hit: Option<(PathBuf, ExportResult)> = None;
            let mut inflight_rx: Option<
                tokio::sync::watch::Receiver<Option<Result<ExportResult, String>>>,
            > = None;

            {
                let mut slot = state.prebake.lock().unwrap();
                if let Some(ref ready) = slot.ready {
                    if &ready.signature == sig
                        && ready.input_path == orig_input
                        && is_non_empty_file(&ready.temp_path)
                    {
                        ready_hit = slot.ready.take().map(|r| (r.temp_path, r.result));
                    }
                }
                let matches = slot
                    .in_flight
                    .as_ref()
                    .is_some_and(|f| &f.signature == sig && f.input_path == orig_input);
                if ready_hit.is_none() && matches {
                    if let Some(inflight) = slot.adopt_in_flight() {
                        inflight.emit_progress.store(true, Ordering::SeqCst);
                        let cur_p = f32::from_bits(inflight.progress_bits.load(Ordering::Relaxed));
                        let _ = app.emit("export-progress", cur_p);
                        inflight_rx = Some(inflight.done_rx);
                    }
                }
            }

            if let Some(mut rx) = inflight_rx {
                loop {
                    if let Some(outcome) = rx.borrow().clone() {
                        match outcome {
                            Ok(res) => ready_hit = Some((PathBuf::from(&res.output_path), res)),
                            Err(_) if state.export_cancel.load(Ordering::SeqCst) => {
                                return Err("Export cancelled.".to_string());
                            }
                            Err(e) => return Err(e),
                        }
                        break;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }

            if let Some((temp_path, baked)) = ready_hit {
                if is_non_empty_file(&temp_path) {
                    let result = deliver_export(temp_path, delivery, baked).await?;
                    let _ = app.emit("export-progress", 1.0_f32);
                    after_delivery(&app, &result, destination, clip_folder);
                    return Ok(result);
                }
            }
        }
        // Clear any mismatched stale pre-bake before running a fresh export
        state.prebake.lock().unwrap().clear();
    }

    let ext = orig_output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4");
    let seq = PENDING_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_output = unique_temp_path(&orig_output, "edit", seq, ext);
    req.output_path = temp_output.to_string_lossy().to_string();

    let result_res = tokio::task::spawn_blocking(move || {
        wait_for_pending_remux(&orig_input);
        execute_export_cancellable_with_priority(
            ffmpeg_exe(),
            &req,
            cancel_flag,
            true,
            |progress| {
                let _ = app_clone.emit("export-progress", progress);
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?;

    let result = match result_res {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(temp_output);
            return Err(e.to_string());
        }
    };

    let result = deliver_export(temp_output, delivery, result).await?;
    after_delivery(&app, &result, destination, clip_folder);
    Ok(result)
}

#[tauri::command]
pub fn cancel_export(state: State<'_, AppState>) {
    state.export_cancel.store(true, Ordering::SeqCst);
    let mut slot = state.prebake.lock().unwrap();
    for (_, cancel) in &slot.adopted {
        cancel.store(true, Ordering::SeqCst);
    }
    slot.clear();
}

#[tauri::command]
pub async fn copy_clip_to_clipboard(
    state: State<'_, AppState>,
    path: String,
) -> Result<(), String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    tokio::task::spawn_blocking(move || {
        let p = validate_clip_path(&path, &clip_folder, true)?;
        wait_for_pending_remux(&p);
        copy_file_to_clipboard(&p).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn delete_clip_file(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    tokio::task::spawn_blocking(move || {
        let p = validate_clip_path(&path, &clip_folder, true)?;
        cancel_and_wait_pending_remux(&p);
        delete_clip(&p).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn restore_clip_file(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    tokio::task::spawn_blocking(move || {
        let p = validate_clip_path(&path, &clip_folder, false)?;
        restore_deleted_clip(&p).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn reveal_clip_in_explorer(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let clip_folder = PathBuf::from(state.settings.lock().unwrap().clip_folder.clone());
    let saved_as = LAST_SAVED_AS.lock().unwrap().clone();
    let p = match saved_as {
        Some(saved) if saved == Path::new(&path) && saved.is_file() => saved,
        _ => validate_clip_path(&path, &clip_folder, true)?,
    };
    reveal_in_explorer(&p).map_err(|e| e.to_string())
}

/// Monitors that can be recorded, the main one first.
#[tauri::command]
pub fn list_monitors() -> Vec<crate::capture::monitors::Monitor> {
    crate::capture::monitors::list()
}

#[tauri::command]
pub fn list_audio_devices() -> Vec<AudioDeviceInfo> {
    list_audio_input_devices()
}
