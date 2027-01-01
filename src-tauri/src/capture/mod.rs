pub mod audio;
pub mod game;
pub mod monitors;
#[cfg(windows)]
pub mod nvenc;
pub mod pcm_ring;
pub mod ring_buffer;
pub mod video;
#[cfg(windows)]
mod wgc;

use crate::config::AppSettings;
use audio::{
    assign_audio_slots, enumerate_active_audio_apps, enumerate_processes_toolhelp32,
    foreground_window_pid, friendly_app_name, resolve_ancestor_root_for_pid,
    resolve_root_ancestor_pid, AudioSlotState, DiscoveredAudioApp, ProcessEntry, WasapiMode,
    is_ancestor_process, MAX_APP_AUDIO_SLOTS,
};
use monitors::{Output, View};
use pcm_ring::{frame_index_to_chunk_index, framed_pcm_log_to_wav, PcmRingBuffer, PcmSnapshot};
use ring_buffer::{
    mux_h264_and_pcm_to_mp4, mux_h264_file_and_wavs_to_mp4, remux_fmp4_file_to_mp4,
    remux_fmp4_fragments_to_mp4, remux_fmp4_fragments_to_mp4_cancellable,
    write_fmp4_fragments_to_file, FlushResult, GopRingBuffer, H264GopRingBuffer, H264GopSnapshot,
    RemuxAudioTrack, RingBufferSnapshot,
};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

enum PreparedPayload {
    Fmp4 {
        snapshot: RingBufferSnapshot,
        active_tracks: Vec<RemuxAudioTrack>,
    },
    NvencZeroCopy {
        video: H264GopSnapshot,
        audio_tracks: Vec<(String, PcmSnapshot)>,
    },
}

/// Zero-copy snapshot prepared under the capture lock so FFmpeg remux/mux runs completely lock-free.
pub struct PreparedInstantClip {
    pub output_path: PathBuf,
    pub duration_secs: f64,
    pub audio_track_labels: Vec<String>,
    /// Width and height of the picture.
    pub size: (u32, u32),
    payload: PreparedPayload,
}

impl PreparedInstantClip {
    /// Returns `true` only for the legacy FFmpeg fMP4 fallback path (zero-copy mode uses a single fast mux).
    pub fn supports_two_stage(&self) -> bool {
        matches!(self.payload, PreparedPayload::Fmp4 { .. })
    }

    pub fn finish(self) -> Result<FlushResult, CaptureError> {
        match self.payload {
            PreparedPayload::Fmp4 {
                snapshot,
                active_tracks,
            } => Ok(remux_fmp4_fragments_to_mp4(
                crate::sys::ffmpeg_exe(),
                &snapshot,
                &self.output_path,
                Some(&active_tracks),
            )?),
            PreparedPayload::NvencZeroCopy {
                video,
                audio_tracks,
            } => Ok(mux_h264_and_pcm_to_mp4(
                crate::sys::ffmpeg_exe(),
                &video,
                &audio_tracks,
                &self.output_path,
            )?),
        }
    }

    /// Stage 1 instant save (legacy FFmpeg fallback only): writes encoded fMP4 fragments straight from RAM.
    pub fn flush_raw_instant(&self) -> Result<FlushResult, CaptureError> {
        match &self.payload {
            PreparedPayload::Fmp4 {
                snapshot,
                active_tracks,
            } => {
                let mut res = write_fmp4_fragments_to_file(snapshot, &self.output_path)?;
                res.audio_track_labels = active_tracks.iter().map(|t| t.title.clone()).collect();
                Ok(res)
            }
            PreparedPayload::NvencZeroCopy { .. } => Err(CaptureError::RingBuffer(
                ring_buffer::RingBufferError::RemuxFailed(
                    "Two-stage raw flush is only supported in FFmpeg fallback mode".to_string(),
                ),
            )),
        }
    }

    /// Stage 2 background remux (legacy FFmpeg fallback only).
    pub fn remux_in_background_from_ram(self, cancel: &AtomicBool) -> Result<bool, CaptureError> {
        match self.payload {
            PreparedPayload::Fmp4 {
                snapshot,
                active_tracks,
            } => {
                let res = remux_fmp4_fragments_to_mp4_cancellable(
                    crate::sys::ffmpeg_exe(),
                    &snapshot,
                    &self.output_path,
                    Some(&active_tracks),
                    cancel,
                )?;
                Ok(res.is_some())
            }
            PreparedPayload::NvencZeroCopy { .. } => Ok(false),
        }
    }
}

const DISCORD_EXES: &[&str] = &["discord.exe", "discordptb.exe", "discordcanary.exe"];
/// Apps that never get their own audio track: Windows shell parts, launchers (capturing one also
/// captures the game it started, doubling the sound), and tools that replay other apps' audio.
const IGNORED_AUDIO_EXES: &[&str] = &[
    "epicgameslauncher.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "battle.net.exe",
    "eadesktop.exe",
    "ubisoftconnect.exe",
    "upc.exe",
    "galaxyclient.exe",
    "voicemeeter.exe",
    "voicemeeterpro.exe",
    "voicemeeter8.exe",
    "voicemeeter8x64.exe",
    "obs64.exe",
    "medal.exe",
    "nvcontainer.exe",
    "nvidia overlay.exe",
    "quickclipping.exe",
    "msedgewebview2.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "explorer.exe",
    "dwm.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "applicationframehost.exe",
    "lockapp.exe",
];

fn upsert_priority_app(
    discovered: &mut Vec<DiscoveredAudioApp>,
    exe_lower: String,
    display_name: String,
    root_pid: u32,
    force_priority_without_audio_session: bool,
) {
    if let Some(existing) = discovered.iter_mut().find(|d| d.exe_lower == exe_lower) {
        existing.priority = true;
        // Preserve the WASAPI-verified process tree root when the session is already active
        if !existing.is_active {
            existing.root_pid = root_pid;
        }
    } else {
        discovered.push(DiscoveredAudioApp {
            exe_lower,
            display_name,
            root_pid,
            is_active: false,
            priority: force_priority_without_audio_session,
        });
    }
}

/// Keeps the apps that deserve a track of their own. An app that started another audible app is
/// dropped, because capturing its process tree would record the other app twice.
fn select_recordable_apps(
    sessions: Vec<DiscoveredAudioApp>,
    procs: &[ProcessEntry],
) -> Vec<DiscoveredAudioApp> {
    let is_allowed = |d: &DiscoveredAudioApp| !IGNORED_AUDIO_EXES.contains(&d.exe_lower.as_str());
    let allowed: Vec<DiscoveredAudioApp> = sessions.into_iter().filter(is_allowed).collect();
    allowed
        .iter()
        .filter(|d| {
            DISCORD_EXES.contains(&d.exe_lower.as_str())
                || !allowed
                    .iter()
                    .any(|other| is_ancestor_process(procs, d.root_pid, other.root_pid))
        })
        .cloned()
        .collect()
}

/// Discovers every app with an audio session (music players, browsers, calls...), always
/// prioritizing the current foreground game/app and Discord (even before voice starts).
fn discover_audio_apps() -> (Vec<ProcessEntry>, Vec<DiscoveredAudioApp>) {
    let procs = enumerate_processes_toolhelp32();
    let all_sessions = enumerate_active_audio_apps(&procs);

    let fg_exe_opt: Option<(u32, String, String)> = foreground_window_pid()
        .and_then(|fg_pid| resolve_ancestor_root_for_pid(&procs, fg_pid))
        .and_then(|(root_pid, exe_name)| {
            let exe_lower = exe_name.to_ascii_lowercase();
            (!IGNORED_AUDIO_EXES.contains(&exe_lower.as_str()))
                .then_some((root_pid, exe_name, exe_lower))
        });

    let mut discovered = select_recordable_apps(all_sessions, &procs);

    // 1. Prioritize the current foreground game/app
    if let Some((root_pid, exe_name, exe_lower)) = fg_exe_opt {
        upsert_priority_app(
            &mut discovered,
            exe_lower,
            friendly_app_name(&exe_name),
            root_pid,
            false,
        );
    }

    // 2. Always prioritize Discord whenever it is running (even before anyone speaks)
    for &exe in DISCORD_EXES {
        if let Some(pid) = resolve_root_ancestor_pid(&procs, exe) {
            upsert_priority_app(
                &mut discovered,
                exe.to_string(),
                friendly_app_name(exe),
                pid,
                true,
            );
        }
    }

    (procs, discovered)
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("Capture engine is not running")]
    NotRunning,
    #[error("Invalid state transition from {0:?} to {1:?}")]
    InvalidTransition(CaptureState, CaptureState),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("No game to record yet. Open your game and try again")]
    NoGame,
    #[error("No image from the monitor. Check that it is connected and on, or choose another one in Settings")]
    NoImage,
    #[error("Ring buffer error: {0}")]
    RingBuffer(#[from] ring_buffer::RingBufferError),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CaptureState {
    Idle,
    Buffering,
    Recording,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureStatus {
    pub state: CaptureState,
    pub buffered_secs: f64,
    pub buffered_mb: f64,
    pub manual_recording_secs: f64,
    pub last_error: Option<String>,
    /// Capture is running but Windows is not delivering desktop images (clips would be black).
    pub no_video_signal: bool,
    /// Only the game is recorded and no game is open, so nothing is being added to the buffer.
    pub waiting_for_game: bool,
}

/// Byte budget that always fits the chosen clip length: the bitrate ceiling plus 35% headroom.
/// There is no fixed cap, which would silently shorten clips; Settings warns about heavy choices.
fn video_buffer_budget(settings: &AppSettings) -> usize {
    let bytes = (settings.bitrate_kbps as u64 + 512) * 1000 / 8 * settings.replay_buffer_secs as u64;
    ((bytes as f64 * 1.35) as usize).max(32 * 1024 * 1024)
}

/// Memory installed in the PC, or 0 when Windows does not answer.
pub fn total_ram_bytes() -> u64 {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut info = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&mut info) }.is_ok() {
            return info.ullTotalPhys;
        }
    }
    0
}

fn unique_clip_path(clip_dir: &std::path::Path, prefix: &str) -> PathBuf {
    static LAST_STAMP: std::sync::OnceLock<Mutex<std::collections::HashMap<String, (String, u32)>>> =
        std::sync::OnceLock::new();
    let base_stamp = chrono::Local::now()
        .format(&format!("{prefix}_%d-%m-%y_%H-%M-%S"))
        .to_string();
    let mut guard = LAST_STAMP
        .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap();
    let mut seq = match guard.get(prefix) {
        Some((prev_stamp, prev_seq)) if prev_stamp == &base_stamp => prev_seq + 1,
        _ => 1,
    };
    loop {
        let candidate = if seq == 1 {
            clip_dir.join(format!("{base_stamp}.mp4"))
        } else {
            clip_dir.join(format!("{base_stamp}_{seq}.mp4"))
        };
        if !candidate.exists() {
            guard.insert(prefix.to_string(), (base_stamp, seq));
            return candidate;
        }
        seq += 1;
    }
}

/// Adds which monitor a clip shows to its file name.
fn labeled_path(path: &std::path::Path, label: Option<&str>) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    match label {
        Some(label) => path.with_file_name(format!("{stem}_{label}.mp4")),
        None => path.to_path_buf(),
    }
}

struct ManualTeeState {
    temp_path: PathBuf,
    final_path: PathBuf,
    file: std::io::BufWriter<File>,
    wrote_init: bool,
    started_at: Instant,
    fragment_count: usize,
    write_error: Option<String>,
}

/// Snapshot of sinks and metadata detached from `CaptureEngine` under lock so
/// WAV expansion and FFmpeg muxing run without blocking `state.capture`.
pub struct PreparedManualStop(PreparedManualStopInner);

/// A finished recording and the size of its picture.
pub type FinishedRecording = (FlushResult, (u32, u32));

/// Video of a manual recording: where it is written and its final clip.
#[cfg(windows)]
struct ManualVideo {
    h264_path: PathBuf,
    final_path: PathBuf,
    size: (u32, u32),
}

/// One more video recorded next to the main one, with its own buffer.
#[cfg(windows)]
struct ExtraVideo {
    output: Output,
    ring: Arc<Mutex<H264GopRingBuffer>>,
    manual_sink: Arc<Mutex<Option<video::ManualVideoSink>>>,
    force_idr: Arc<AtomicBool>,
    no_signal: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

enum PreparedManualStopInner {
    #[cfg(windows)]
    NvencZeroCopy {
        meta: ManualNvencMeta,
        vid_sinks: Vec<Option<video::ManualVideoSink>>,
        mic_sink: Option<audio::ManualAudioSink>,
        app_sinks: Vec<Option<audio::ManualAudioSink>>,
        app_titles: Vec<String>,
    },
    LegacyFmp4 {
        tee: ManualTeeState,
        active_tracks: Vec<RemuxAudioTrack>,
        size: (u32, u32),
    },
}

/// Keeps the raw video of a recording that could not be finalized and tells the user where it is.
fn keep_raw_recording(
    cleanup: &mut crate::sys::TempFileGuard,
    raw_path: &std::path::Path,
    reason: impl std::fmt::Display,
) -> CaptureError {
    cleanup.disarm();
    CaptureError::Io(std::io::Error::other(format!(
        "{reason}. The raw video was kept at {}",
        raw_path.display()
    )))
}

impl PreparedManualStop {
    /// Writes the final clip of each recorded video, the main one first.
    pub fn finish(self) -> Vec<Result<FinishedRecording, CaptureError>> {
        match self.0 {
            #[cfg(windows)]
            PreparedManualStopInner::NvencZeroCopy {
                meta,
                vid_sinks,
                mic_sink,
                app_sinks,
                app_titles,
            } => {
                let mut log_paths = vec![meta.mic_log_path.clone()];
                log_paths.extend(meta.app_log_paths.iter().cloned());
                let _log_cleanup = crate::sys::TempFileGuard::from_paths(log_paths);
                let mut audio_err: Option<String> = None;
                let mic_has_audio = match mic_sink {
                    Some(mut s) => {
                        if let Err(e) = s.file.flush() {
                            audio_err = audio_err.or_else(|| Some(format!("Mic flush failed: {e}")));
                        }
                        if let Some(err) = s.write_error.take() {
                            audio_err = audio_err.or(Some(err));
                        }
                        let a = s.has_audio;
                        drop(s);
                        a
                    }
                    None => false,
                };
                let mut app_has_audio = vec![false; MAX_APP_AUDIO_SLOTS];
                for (i, sink_opt) in app_sinks.into_iter().enumerate() {
                    if let Some(mut s) = sink_opt {
                        if let Err(e) = s.file.flush() {
                            audio_err = audio_err.or_else(|| Some(format!("Audio {i} flush failed: {e}")));
                        }
                        if let Some(err) = s.write_error.take() {
                            audio_err = audio_err.or(Some(err));
                        }
                        app_has_audio[i] = s.has_audio;
                        drop(s);
                    }
                }
                let finish_video = |video: &ManualVideo,
                                    sink: Option<video::ManualVideoSink>|
                 -> Result<FinishedRecording, CaptureError> {
                let mut cleanup =
                    crate::sys::TempFileGuard::from_paths(vec![video.h264_path.clone()]);
                let mut sink_err = audio_err.clone();
                let (start_frame, frame_count, gop_count) = match sink {
                    Some(mut s) => {
                        if let Err(e) = s.file.flush() {
                            sink_err = sink_err.or_else(|| Some(format!("Video flush failed: {e}")));
                        }
                        if let Some(err) = s.write_error.take() {
                            sink_err = sink_err.or(Some(err));
                        }
                        (s.start_frame_index, s.frame_count, s.gop_count)
                    }
                    None => (0, 0, 0),
                };
                if frame_count == 0 {
                    return Err(match sink_err {
                        Some(err) => CaptureError::Io(std::io::Error::other(err)),
                        None => CaptureError::RingBuffer(ring_buffer::RingBufferError::EmptyBuffer),
                    });
                }
                if let Some(err) = sink_err {
                    return Err(keep_raw_recording(&mut cleanup, &video.h264_path, err));
                }

                let start_chunk = frame_index_to_chunk_index(start_frame, meta.fps);
                let end_chunk = frame_index_to_chunk_index(start_frame + frame_count, meta.fps);

                let mut wav_cleanup = crate::sys::TempFileGuard::new();
                let muxed = (|| -> Result<FlushResult, CaptureError> {
                let mut wav_tracks: Vec<(String, PathBuf)> = Vec::new();
                for i in 0..MAX_APP_AUDIO_SLOTS {
                    if !app_has_audio[i] {
                        continue;
                    }
                    let wav_path = meta.app_log_paths[i].with_extension("wav.tmp");
                    wav_cleanup.track(wav_path.clone());
                    if framed_pcm_log_to_wav(&meta.app_log_paths[i], start_chunk, end_chunk, &wav_path)? {
                        let title = app_titles
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| format!("App {}", i + 1));
                        wav_tracks.push((title, wav_path));
                    }
                }
                if mic_has_audio {
                    let wav_path = meta.mic_log_path.with_extension("wav.tmp");
                    wav_cleanup.track(wav_path.clone());
                    if framed_pcm_log_to_wav(&meta.mic_log_path, start_chunk, end_chunk, &wav_path)? {
                        wav_tracks.push(("Microphone".to_string(), wav_path));
                    }
                }

                Ok(mux_h264_file_and_wavs_to_mp4(
                    crate::sys::ffmpeg_exe(),
                    &video.h264_path,
                    meta.fps,
                    frame_count,
                    gop_count,
                    &wav_tracks,
                    &video.final_path,
                )?)
                })();
                muxed
                    .map(|res| (res, video.size))
                    .map_err(|e| keep_raw_recording(&mut cleanup, &video.h264_path, e))
                };
                meta.videos
                    .iter()
                    .zip(vid_sinks)
                    .map(|(video, sink)| finish_video(video, sink))
                    .collect()
            }
            PreparedManualStopInner::LegacyFmp4 {
                mut tee,
                active_tracks,
                size,
            } => vec![(|| {
                let mut cleanup = crate::sys::TempFileGuard::from_paths(vec![tee.temp_path.clone()]);
                let flush_err = tee.file.flush().err();
                let write_err = tee.write_error.take();
                drop(tee.file);

                let write_err = write_err.or_else(|| flush_err.map(|e| e.to_string()));
                if !tee.wrote_init || tee.fragment_count == 0 {
                    return Err(match write_err {
                        Some(err) => CaptureError::Io(std::io::Error::other(err)),
                        None => CaptureError::RingBuffer(ring_buffer::RingBufferError::EmptyBuffer),
                    });
                }
                if let Some(err) = write_err {
                    return Err(keep_raw_recording(&mut cleanup, &tee.temp_path, err));
                }

                let dur = tee.started_at.elapsed().as_secs_f64();
                remux_fmp4_file_to_mp4(
                    crate::sys::ffmpeg_exe(),
                    &tee.temp_path,
                    &tee.final_path,
                    dur,
                    tee.fragment_count,
                    Some(&active_tracks),
                )
                .map(|res| (res, size))
                .map_err(|e| keep_raw_recording(&mut cleanup, &tee.temp_path, e))
            })()],
        }
    }
}

#[cfg(windows)]
struct ManualNvencMeta {
    videos: Vec<ManualVideo>,
    mic_log_path: PathBuf,
    app_log_paths: Vec<PathBuf>,
    fps: u32,
    started_at: Instant,
}

struct RunningSession {
    stop_flag: Arc<AtomicBool>,
    child: Option<Child>,
    video_alive: Option<Arc<AtomicBool>>,
    is_zero_copy: bool,
    fps: u32,
    threads: Vec<JoinHandle<()>>,
}

pub struct CaptureEngine {
    state: CaptureState,
    ring_buffer: Arc<Mutex<GopRingBuffer>>,
    h264_ring: Arc<Mutex<H264GopRingBuffer>>,
    mic_pcm_ring: Arc<Mutex<PcmRingBuffer>>,
    app_pcm_rings: Vec<Arc<Mutex<PcmRingBuffer>>>,
    manual_tee: Arc<Mutex<Option<ManualTeeState>>>,
    #[cfg(windows)]
    manual_video_sink: Arc<Mutex<Option<video::ManualVideoSink>>>,
    #[cfg(windows)]
    manual_mic_sink: Arc<Mutex<Option<audio::ManualAudioSink>>>,
    #[cfg(windows)]
    manual_app_sinks: Vec<Arc<Mutex<Option<audio::ManualAudioSink>>>>,
    #[cfg(windows)]
    force_manual_idr: Arc<AtomicBool>,
    #[cfg(windows)]
    manual_nvenc_meta: Option<ManualNvencMeta>,
    mic_slot: Arc<AudioSlotState>,
    app_slots: Vec<Arc<AudioSlotState>>,
    session_start: Option<Instant>,
    last_error: Arc<Mutex<Option<String>>>,
    no_video_signal: Arc<AtomicBool>,
    waiting_for_game: Arc<AtomicBool>,
    /// What the main video shows, and the videos recorded next to it.
    main_output: Option<Output>,
    #[cfg(windows)]
    extra_videos: Vec<ExtraVideo>,
    session: Option<RunningSession>,
    /// Manual recording that was still running when capture stopped, waiting to be muxed.
    interrupted_recording: Option<PreparedManualStop>,
}

impl Default for CaptureEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureEngine {
    pub fn new() -> Self {
        let app_slots = (0..MAX_APP_AUDIO_SLOTS)
            .map(|_| Arc::new(AudioSlotState::new()))
            .collect();
        let app_pcm_rings = (0..MAX_APP_AUDIO_SLOTS)
            .map(|_| Arc::new(Mutex::new(PcmRingBuffer::new(150.0))))
            .collect();
        #[cfg(windows)]
        let manual_app_sinks = (0..MAX_APP_AUDIO_SLOTS)
            .map(|_| Arc::new(Mutex::new(None)))
            .collect();
        Self {
            state: CaptureState::Idle,
            ring_buffer: Arc::new(Mutex::new(GopRingBuffer::new(
                150.0,
                512 * 1024 * 1024,
                0.5,
            ))),
            h264_ring: Arc::new(Mutex::new(H264GopRingBuffer::new(
                60,
                150.0,
                512 * 1024 * 1024,
            ))),
            mic_pcm_ring: Arc::new(Mutex::new(PcmRingBuffer::new(150.0))),
            app_pcm_rings,
            manual_tee: Arc::new(Mutex::new(None)),
            #[cfg(windows)]
            manual_video_sink: Arc::new(Mutex::new(None)),
            #[cfg(windows)]
            manual_mic_sink: Arc::new(Mutex::new(None)),
            #[cfg(windows)]
            manual_app_sinks,
            #[cfg(windows)]
            force_manual_idr: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            manual_nvenc_meta: None,
            mic_slot: Arc::new(AudioSlotState::with_label("microphone", "Microphone")),
            app_slots,
            session_start: None,
            last_error: Arc::new(Mutex::new(None)),
            no_video_signal: Arc::new(AtomicBool::new(false)),
            waiting_for_game: Arc::new(AtomicBool::new(false)),
            main_output: None,
            #[cfg(windows)]
            extra_videos: Vec::new(),
            session: None,
            interrupted_recording: None,
        }
    }

    pub fn validate_transition(from: CaptureState, to: CaptureState) -> Result<(), CaptureError> {
        match (from, to) {
            (CaptureState::Idle, CaptureState::Buffering)
            | (CaptureState::Buffering, CaptureState::Recording)
            | (CaptureState::Recording, CaptureState::Buffering)
            | (CaptureState::Buffering, CaptureState::Idle)
            | (CaptureState::Recording, CaptureState::Idle)
            | (CaptureState::Idle, CaptureState::Recording) => Ok(()),
            _ => Err(CaptureError::InvalidTransition(from, to)),
        }
    }

    pub fn status(&self) -> CaptureStatus {
        let is_zero_copy = self
            .session
            .as_ref()
            .map(|s| s.is_zero_copy)
            .unwrap_or(false);

        let (buffered_secs, mut buffered_bytes) = if is_zero_copy {
            let h264 = self.h264_ring.lock().unwrap();
            let mut total_b = h264.buffered_bytes();
            let dur = h264.buffered_duration_secs();
            drop(h264);
            total_b += self.mic_pcm_ring.lock().unwrap().buffered_bytes();
            for r in &self.app_pcm_rings {
                total_b += r.lock().unwrap().buffered_bytes();
            }
            (dur, total_b)
        } else {
            let rb = self.ring_buffer.lock().unwrap();
            (rb.buffered_duration_secs(), rb.buffered_bytes())
        };

        let mut manual_secs = self
            .manual_tee
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t.started_at.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        #[cfg(windows)]
        if manual_secs == 0.0 {
            if let Some(ref meta) = self.manual_nvenc_meta {
                manual_secs = meta.started_at.elapsed().as_secs_f64();
            }
        }

        let mut last_error = self.last_error.lock().unwrap().clone();
        let mut no_video_signal = self.no_video_signal.load(Ordering::Relaxed);
        #[cfg(windows)]
        for extra in &self.extra_videos {
            last_error = last_error.or_else(|| extra.last_error.lock().unwrap().clone());
            no_video_signal |= extra.no_signal.load(Ordering::Relaxed);
            buffered_bytes += extra.ring.lock().unwrap().buffered_bytes();
        }

        CaptureStatus {
            state: self.state,
            buffered_secs,
            buffered_mb: (buffered_bytes as f64) / 1_000_000.0,
            manual_recording_secs: manual_secs,
            last_error,
            no_video_signal: self.state != CaptureState::Idle && no_video_signal,
            waiting_for_game: self.state != CaptureState::Idle
                && self.waiting_for_game.load(Ordering::Relaxed),
        }
    }

    fn collect_active_audio_tracks(&self, window_ms: Option<u64>) -> Vec<RemuxAudioTrack> {
        let now_ms = self
            .session_start
            .map(|s| s.elapsed().as_millis() as u64)
            .unwrap_or(0);

        let is_slot_audible = |slot: &AudioSlotState| -> bool {
            match window_ms {
                Some(win) => {
                    let last = slot.last_active_ms.load(Ordering::Relaxed);
                    last > 0 && now_ms.saturating_sub(last) <= win
                }
                None => slot.active_in_manual.load(Ordering::Relaxed),
            }
        };

        let mut tracks = Vec::new();
        // Put captured applications first (input indices 1..=MAX_APP_AUDIO_SLOTS)
        for (i, slot) in self.app_slots.iter().enumerate() {
            if is_slot_audible(slot) {
                let title = slot
                    .app
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|a| a.display_name.clone())
                    .unwrap_or_else(|| format!("App {}", i + 1));
                tracks.push(RemuxAudioTrack {
                    input_index: 1 + i,
                    title,
                });
            }
        }
        // Microphone last (input index 0) if audible
        if is_slot_audible(&self.mic_slot) {
            tracks.push(RemuxAudioTrack {
                input_index: 0,
                title: "Microphone".to_string(),
            });
        }

        // If nothing produced audible sound during the clip, return empty so the MP4 is video-only
        // instead of inventing a bogus track for a silent background app.
        tracks
    }

    /// Starts the single-NVENC background replay buffer session (WGC/DXGI + Mic + 8 auto-isolated per-app WASAPI pipes).
    pub fn start_buffering(&mut self, settings: &AppSettings) -> Result<(), CaptureError> {
        if self.session.is_some() {
            return Ok(());
        }
        Self::validate_transition(self.state, CaptureState::Buffering)?;
        *self.last_error.lock().unwrap() = None;

        let mut outputs = monitors::plan(settings, &monitors::list());
        let extra_outputs = outputs.split_off(1);
        let main_output = outputs.remove(0);
        let requested_size = (settings.width, settings.height);
        let requested_kbps = settings.bitrate_kbps;
        let mut settings = settings.clone();
        main_output.apply_to(&mut settings);
        self.main_output = Some(main_output.clone());

        let max_bytes = video_buffer_budget(&settings);

        {
            let mut rb = self.ring_buffer.lock().unwrap();
            rb.clear();
            rb.update_limits(settings.replay_buffer_secs as f64, max_bytes);
        }
        {
            let mut h264 = self.h264_ring.lock().unwrap();
            h264.clear();
            h264.update_limits(settings.fps, settings.replay_buffer_secs as f64, max_bytes);
        }
        {
            let mut mic_r = self.mic_pcm_ring.lock().unwrap();
            mic_r.clear();
            mic_r.set_paused(false);
            mic_r.update_max_duration(settings.replay_buffer_secs as f64);
        }
        for r in &self.app_pcm_rings {
            let mut guard = r.lock().unwrap();
            guard.clear();
            guard.set_paused(false);
            guard.update_max_duration(settings.replay_buffer_secs as f64);
        }
        self.waiting_for_game.store(false, Ordering::Relaxed);

        // Reset slot state for fresh session
        self.mic_slot.last_active_ms.store(0, Ordering::Relaxed);
        self.mic_slot.active_in_manual.store(false, Ordering::Relaxed);
        for slot in &self.app_slots {
            slot.pid.store(0, Ordering::Relaxed);
            slot.last_active_ms.store(0, Ordering::Relaxed);
            slot.active_in_manual.store(false, Ordering::Relaxed);
            *slot.app.lock().unwrap() = None;
        }

        let evict_silence_ms = ((settings.replay_buffer_secs as u64) + 15) * 1000;

        // Initial discovery of all active audio apps (auto-prioritizing foreground game + Discord)
        let (procs, discovered) = discover_audio_apps();
        assign_audio_slots(&self.app_slots, &discovered, &procs, 0, evict_silence_ms, false);

        // Primary path on NVIDIA GPUs: true zero-copy D3D11 -> NVENC + sparse PCM rings (0 FFmpeg processes while gaming)
        #[cfg(windows)]
        if nvenc::is_available() {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let video_alive = Arc::new(AtomicBool::new(false));
            let start_instant = Instant::now();
            self.session_start = Some(start_instant);
            let mut threads = Vec::new();

            // Zero-copy GPU video threads: the main picture and, when asked, one per extra monitor
            self.no_video_signal.store(false, Ordering::Relaxed);
            let mut audio_rings = vec![Arc::clone(&self.mic_pcm_ring)];
            audio_rings.extend(self.app_pcm_rings.iter().cloned());
            self.extra_videos = extra_outputs
                .iter()
                .map(|output| {
                    let mut own = settings.clone();
                    output.apply_to(&mut own);
                    ExtraVideo {
                        output: output.clone(),
                        ring: Arc::new(Mutex::new(H264GopRingBuffer::new(
                            own.fps,
                            own.replay_buffer_secs as f64,
                            video_buffer_budget(&own),
                        ))),
                        manual_sink: Arc::new(Mutex::new(None)),
                        force_idr: Arc::new(AtomicBool::new(false)),
                        no_signal: Arc::new(AtomicBool::new(false)),
                        last_error: Arc::new(Mutex::new(None)),
                    }
                })
                .collect();
            let (fps, cq, capture_cursor) = (
                settings.fps,
                settings.video_quality.cq(),
                settings.capture_cursor,
            );
            let mut spawn_video = |output: &Output,
                                   ring: &Arc<Mutex<H264GopRingBuffer>>,
                                   manual_sink: &Arc<Mutex<Option<video::ManualVideoSink>>>,
                                   force_idr: &Arc<AtomicBool>,
                                   alive: Arc<AtomicBool>,
                                   error: &Arc<Mutex<Option<String>>>,
                                   no_signal: &Arc<AtomicBool>,
                                   waiting: Arc<AtomicBool>,
                                   audio_rings: Vec<Arc<Mutex<PcmRingBuffer>>>| {
                let output = output.clone();
                let ring = Arc::clone(ring);
                let manual_sink = Arc::clone(manual_sink);
                let force_idr = Arc::clone(force_idr);
                let error = Arc::clone(error);
                let no_signal = Arc::clone(no_signal);
                let sf = Arc::clone(&stop_flag);
                threads.push(std::thread::spawn(move || {
                    video::run_video_nvenc_loop(
                        output.size.0,
                        output.size.1,
                        fps,
                        nvenc::EncodeQuality {
                            cq,
                            max_kbps: output.bitrate_kbps,
                        },
                        output.view,
                        capture_cursor,
                        ring,
                        audio_rings,
                        manual_sink,
                        force_idr,
                        alive,
                        error,
                        no_signal,
                        waiting,
                        sf,
                        start_instant,
                    );
                }));
            };
            spawn_video(
                &main_output,
                &self.h264_ring,
                &self.manual_video_sink,
                &self.force_manual_idr,
                Arc::clone(&video_alive),
                &self.last_error,
                &self.no_video_signal,
                Arc::clone(&self.waiting_for_game),
                audio_rings,
            );
            for extra in &self.extra_videos {
                // Only the main video decides whether the session lives and the audio is paused
                spawn_video(
                    &extra.output,
                    &extra.ring,
                    &extra.manual_sink,
                    &extra.force_idr,
                    Arc::new(AtomicBool::new(false)),
                    &extra.last_error,
                    &extra.no_signal,
                    Arc::new(AtomicBool::new(false)),
                    Vec::new(),
                );
            }

            // Track 0: Microphone sparse PCM ring writer
            {
                let sf = Arc::clone(&stop_flag);
                let mic_en = settings.mic_enabled;
                let mic_id = settings.mic_device_id.clone();
                let slot = Arc::clone(&self.mic_slot);
                let ring = Arc::clone(&self.mic_pcm_ring);
                let manual_sink = Arc::clone(&self.manual_mic_sink);
                threads.push(std::thread::spawn(move || {
                    audio::run_wasapi_ring_writer(
                        WasapiMode::Microphone,
                        mic_en,
                        mic_id,
                        slot,
                        ring,
                        manual_sink,
                        sf,
                        start_instant,
                    );
                }));
            }

            // Tracks 1..=8: Auto-isolated per-app Process Loopback sparse PCM ring writers
            for i in 0..MAX_APP_AUDIO_SLOTS {
                let sf = Arc::clone(&stop_flag);
                let slot = Arc::clone(&self.app_slots[i]);
                let ring = Arc::clone(&self.app_pcm_rings[i]);
                let manual_sink = Arc::clone(&self.manual_app_sinks[i]);
                threads.push(std::thread::spawn(move || {
                    audio::run_wasapi_ring_writer(
                        WasapiMode::IsolatedAppInclude,
                        false,
                        None,
                        slot,
                        ring,
                        manual_sink,
                        sf,
                        start_instant,
                    );
                }));
            }

            // Audio session watcher thread (same discovery rules)
            {
                let sf = Arc::clone(&stop_flag);
                let slots = self.app_slots.clone();
                let manual_sink_ref = Arc::clone(&self.manual_video_sink);
                threads.push(std::thread::spawn(move || {
                    while !sf.load(Ordering::Relaxed) {
                        for _ in 0..12 {
                            if sf.load(Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(250));
                        }
                        let (procs, discovered) = discover_audio_apps();
                        let now_ms = start_instant.elapsed().as_millis() as u64;
                        let is_manual = manual_sink_ref.lock().unwrap().is_some();
                        assign_audio_slots(
                            &slots,
                            &discovered,
                            &procs,
                            now_ms,
                            evict_silence_ms,
                            is_manual,
                        );
                    }
                }));
            }

            // Wait briefly for D3D11 + NVENC init; if it fails cleanly, fall through to FFmpeg fallback
            let mut nvenc_ready = false;
            for _ in 0..60 {
                if video_alive.load(Ordering::Acquire) {
                    nvenc_ready = true;
                    break;
                }
                if self.last_error.lock().unwrap().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }

            // No NVENC error means only the desktop image is unavailable (lock screen, UAC, RDP).
            // The capture loop keeps retrying, so stay on the zero-copy path.
            if !nvenc_ready && self.last_error.lock().unwrap().is_none() {
                video_alive.store(true, Ordering::Release);
                nvenc_ready = true;
            }

            if nvenc_ready {
                self.session = Some(RunningSession {
                    stop_flag,
                    child: None,
                    video_alive: Some(video_alive),
                    is_zero_copy: true,
                    fps: settings.fps,
                    threads,
                });
                self.state = CaptureState::Buffering;
                return Ok(());
            }

            // NVENC failed to initialize (e.g. non-NVIDIA primary display) -> cleanly tear down and fall back
            stop_flag.store(true, Ordering::SeqCst);
            self.mic_slot.notify_wake();
            for slot in &self.app_slots {
                slot.notify_wake();
            }
            for h in threads {
                let _ = h.join();
            }
            *self.last_error.lock().unwrap() = None;
            self.no_video_signal.store(false, Ordering::Relaxed);
            self.extra_videos.clear();
        }

        // FFmpeg encodes a single video: separate monitors share one clip here
        if !extra_outputs.is_empty() {
            settings.width = requested_size.0;
            settings.height = requested_size.1;
            settings.bitrate_kbps = requested_kbps;
            settings.capture_source = crate::config::CaptureSource::AllTogether;
            let together = monitors::plan(&settings, &monitors::list()).remove(0);
            together.apply_to(&mut settings);
            let max_bytes = video_buffer_budget(&settings);
            self.ring_buffer
                .lock()
                .unwrap()
                .update_limits(settings.replay_buffer_secs as f64, max_bytes);
            self.main_output = Some(together);
        }

        let id = Uuid::new_v4().simple().to_string();
        let vid_pipe = format!(r"\\.\pipe\quickclipping_vid_{id}");
        let mic_pipe = format!(r"\\.\pipe\quickclipping_aud_mic_{id}");
        let app_pipes: Vec<String> = (0..MAX_APP_AUDIO_SLOTS)
            .map(|i| format!(r"\\.\pipe\quickclipping_aud_app{i}_{id}"))
            .collect();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let start_instant = Instant::now();
        self.session_start = Some(start_instant);
        let mut threads = Vec::new();

        // Spawn video + mic + 8 per-app isolated pipe producer threads BEFORE launching FFmpeg
        #[cfg(windows)]
        {
            let sf = Arc::clone(&stop_flag);
            let vp = vid_pipe.clone();
            let view = self.main_output.as_ref().map_or(View::Game, |o| o.view.clone());
            let waiting = Arc::clone(&self.waiting_for_game);
            let (w, h, fps, capture_cursor) = (
                settings.width,
                settings.height,
                settings.fps,
                settings.capture_cursor,
            );
            threads.push(std::thread::spawn(move || {
                video::run_video_pipe_writer(
                    vp, w, h, fps, view, capture_cursor, waiting, sf, start_instant,
                );
            }));

            // Track 0: Microphone
            {
                let sf = Arc::clone(&stop_flag);
                let pipe = mic_pipe.clone();
                let mic_en = settings.mic_enabled;
                let mic_id = settings.mic_device_id.clone();
                let slot = Arc::clone(&self.mic_slot);
                threads.push(std::thread::spawn(move || {
                    audio::run_wasapi_pipe_writer(
                        pipe,
                        WasapiMode::Microphone,
                        mic_en,
                        mic_id,
                        slot,
                        sf,
                        start_instant,
                    );
                }));
            }

            // Tracks 1..=8: Auto-isolated per-app Process Loopback slots
            for (i, pipe) in app_pipes.iter().enumerate() {
                let sf = Arc::clone(&stop_flag);
                let pipe = pipe.clone();
                let slot = Arc::clone(&self.app_slots[i]);
                threads.push(std::thread::spawn(move || {
                    audio::run_wasapi_pipe_writer(
                        pipe,
                        WasapiMode::IsolatedAppInclude,
                        false,
                        None,
                        slot,
                        sf,
                        start_instant,
                    );
                }));
            }

            // Audio session watcher thread: polls Windows Volume Mixer every 3s to auto-bind new apps
            {
                let sf = Arc::clone(&stop_flag);
                let slots = self.app_slots.clone();
                let manual_tee_ref = Arc::clone(&self.manual_tee);
                threads.push(std::thread::spawn(move || {
                    while !sf.load(Ordering::Relaxed) {
                        for _ in 0..12 {
                            if sf.load(Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(250));
                        }
                        let (procs, discovered) = discover_audio_apps();
                        let now_ms = start_instant.elapsed().as_millis() as u64;
                        let is_manual = manual_tee_ref.lock().unwrap().is_some();
                        assign_audio_slots(
                            &slots,
                            &discovered,
                            &procs,
                            now_ms,
                            evict_silence_ms,
                            is_manual,
                        );
                    }
                }));
            }
        }

        // Brief yield so all CreateNamedPipeW calls are listening before FFmpeg opens them
        std::thread::sleep(Duration::from_millis(100));

        let ffmpeg = crate::sys::ffmpeg_exe();
        let gop_frames = (settings.fps / 2).max(1);
        let maxrate = settings.bitrate_kbps;
        let bufsize = settings.bitrate_kbps * 2;

        let mut cmd = crate::sys::hidden_command(ffmpeg);

        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "nv12",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-s",
            &format!("{}x{}", settings.width, settings.height),
            "-r",
            &settings.fps.to_string(),
            "-i",
            &vid_pipe,
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-i",
            &mic_pipe,
        ]);
        for pipe in &app_pipes {
            cmd.args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i", pipe]);
        }
        cmd.args(["-map", "0:v", "-map", "1:a"]);
        for i in 0..MAX_APP_AUDIO_SLOTS {
            cmd.args(["-map", &format!("{}:a", i + 2)]);
        }
        cmd.args([
            "-threads",
            "2",
            "-filter_threads",
            "1",
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-spatial-aq",
            "1",
            "-rc",
            "vbr",
            "-cq",
            &settings.video_quality.cq().to_string(),
            "-b:v",
            "0",
            "-maxrate",
            &format!("{maxrate}k"),
            "-bufsize",
            &format!("{bufsize}k"),
            "-g",
            &gop_frames.to_string(),
            "-forced-idr",
            "1",
            "-pix_fmt",
            "nv12",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-f",
            "mp4",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "pipe:1",
        ]);

        let mut child = match crate::sys::spawn_managed(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        ) {
            Ok(c) => c,
            Err(e) => {
                stop_flag.store(true, Ordering::Relaxed);
                for h in threads {
                    let _ = h.join();
                }
                return Err(CaptureError::Io(e));
            }
        };

        // Drain FFmpeg stderr on a dedicated thread so the 4 KB pipe buffer never deadlocks
        if let Some(stderr) = child.stderr.take() {
            let err_arc = Arc::clone(&self.last_error);
            threads.push(std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        *err_arc.lock().unwrap() = Some(trimmed.to_string());
                    }
                }
            }));
        }

        if let Some(mut stdout) = child.stdout.take() {
            let rb_arc = Arc::clone(&self.ring_buffer);
            let tee_arc = Arc::clone(&self.manual_tee);
            let err_arc = Arc::clone(&self.last_error);
            let sf = Arc::clone(&stop_flag);
            threads.push(std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                while !sf.load(Ordering::Relaxed) {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let (tee_active, need_init) = {
                                let tee_guard = tee_arc.lock().unwrap();
                                match *tee_guard {
                                    Some(ref tee) => (true, !tee.wrote_init),
                                    None => (false, false),
                                }
                            };
                            let (completed, init_opt) = {
                                let mut rb = rb_arc.lock().unwrap();
                                match rb.push_stream_bytes_with_tee(&buf[..n], tee_active) {
                                    Ok(frags) => {
                                        let init = (need_init && rb.has_init())
                                            .then(|| rb.init_segment().to_vec());
                                        (frags, init)
                                    }
                                    Err(e) => {
                                        *err_arc.lock().unwrap() = Some(e.to_string());
                                        break;
                                    }
                                }
                            };
                            if !completed.is_empty() || init_opt.is_some() {
                                let mut tee_guard = tee_arc.lock().unwrap();
                                if let Some(ref mut tee) = *tee_guard {
                                    if !tee.wrote_init {
                                        if let Some(ref init_bytes) = init_opt {
                                            match tee.file.write_all(init_bytes) {
                                                Ok(()) => tee.wrote_init = true,
                                                Err(e) => {
                                                    tee.write_error.get_or_insert_with(|| {
                                                        format!("Manual recording write failed: {e}")
                                                    });
                                                }
                                            }
                                        }
                                    }
                                    if tee.wrote_init && tee.write_error.is_none() {
                                        for frag in completed {
                                            match tee.file.write_all(&frag) {
                                                Ok(()) => tee.fragment_count += 1,
                                                Err(e) => {
                                                    tee.write_error.get_or_insert_with(|| {
                                                        format!("Manual recording write failed: {e}")
                                                    });
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            }));
        }

        self.session = Some(RunningSession {
            stop_flag,
            child: Some(child),
            video_alive: None,
            is_zero_copy: false,
            fps: settings.fps,
            threads,
        });
        self.state = CaptureState::Buffering;
        Ok(())
    }

    /// Checks whether the background capture session (zero-copy NVENC thread or FFmpeg child)
    /// exited unexpectedly. If dead, cleans up and clears stale ring buffers.
    pub fn check_session_alive(&mut self) -> bool {
        let exited = match self.session.as_mut() {
            Some(s) if s.is_zero_copy => s
                .video_alive
                .as_ref()
                .map(|a| !a.load(Ordering::Acquire))
                .unwrap_or(true),
            Some(s) => s
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
                .is_some(),
            None => false,
        };
        if exited {
            self.stop();
            return false;
        }
        self.session.is_some()
    }

    /// Takes the manual recording that `stop()` detached, if any. Callers must `finish()` it
    /// without holding the engine lock (muxing a long recording takes a while).
    pub fn take_interrupted_recording(&mut self) -> Option<PreparedManualStop> {
        self.interrupted_recording.take()
    }

    /// Stops capture and frees the replay buffer. A manual recording in progress is detached for
    /// `take_interrupted_recording()` instead of being discarded.
    pub fn stop(&mut self) {
        if self.state == CaptureState::Recording {
            self.interrupted_recording = self.prepare_stop_manual_recording().ok();
        }
        if let Some(mut sess) = self.session.take() {
            sess.stop_flag.store(true, Ordering::SeqCst);
            self.mic_slot.notify_wake();
            for slot in &self.app_slots {
                slot.notify_wake();
            }
            if let Some(mut child) = sess.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            for handle in sess.threads {
                let _ = handle.join();
            }
        }
        self.clear_buffers();
        #[cfg(windows)]
        self.extra_videos.clear();
        self.state = CaptureState::Idle;
    }

    fn clear_buffers(&self) {
        self.ring_buffer.lock().unwrap().clear();
        self.h264_ring.lock().unwrap().clear();
        #[cfg(windows)]
        for extra in &self.extra_videos {
            extra.ring.lock().unwrap().clear();
        }
        self.mic_pcm_ring.lock().unwrap().clear();
        for r in &self.app_pcm_rings {
            r.lock().unwrap().clear();
        }
    }

    /// Says what to do about an empty buffer.
    fn explain_empty(&self, error: ring_buffer::RingBufferError) -> CaptureError {
        match error {
            ring_buffer::RingBufferError::EmptyBuffer
                if self.waiting_for_game.load(Ordering::Relaxed) =>
            {
                CaptureError::NoGame
            }
            ring_buffer::RingBufferError::EmptyBuffer
                if self.no_video_signal.load(Ordering::Relaxed) =>
            {
                CaptureError::NoImage
            }
            other => other.into(),
        }
    }

    fn main_size(&self, settings: &AppSettings) -> (u32, u32) {
        self.main_output
            .as_ref()
            .map_or((settings.width, settings.height), |o| o.size)
    }

    /// Captures zero-copy `Arc` snapshots of the RAM buffers in microseconds so callers can drop
    /// the `CaptureManager` lock before running FFmpeg. Returns one clip, or one per monitor when
    /// they are recorded separately; a monitor without any picture is left out.
    pub fn prepare_instant_clips(
        &self,
        settings: &AppSettings,
    ) -> Result<Vec<PreparedInstantClip>, CaptureError> {
        let clip_dir = settings
            .ensure_clip_folder()
            .map_err(|e| CaptureError::Io(std::io::Error::other(e.to_string())))?;
        let output_path = unique_clip_path(&clip_dir, "Clip");
        let size = self.main_size(settings);

        #[cfg(windows)]
        if self.session.as_ref().is_some_and(|s| s.is_zero_copy) {
            let label = self.main_output.as_ref().and_then(|o| o.label.as_deref());
            let path = labeled_path(&output_path, label);
            let mut clips = vec![self.zero_copy_clip(&self.h264_ring, path, size)];
            for extra in &self.extra_videos {
                let path = labeled_path(&output_path, extra.output.label.as_deref());
                clips.push(self.zero_copy_clip(&extra.ring, path, extra.output.size));
            }
            if clips.iter().all(|c| c.is_err()) {
                return clips.remove(0).map(|c| vec![c]);
            }
            return Ok(clips.into_iter().flatten().collect());
        }

        let snapshot = {
            let rb = self.ring_buffer.lock().unwrap();
            rb.snapshot_fragments()
                .map_err(|e| self.explain_empty(e))?
        };
        let active_tracks =
            self.collect_active_audio_tracks(Some(((snapshot.duration_secs + 5.0) * 1000.0) as u64));
        let duration_secs = snapshot.duration_secs;
        let audio_track_labels = active_tracks.iter().map(|t| t.title.clone()).collect();
        Ok(vec![PreparedInstantClip {
            output_path,
            duration_secs,
            audio_track_labels,
            size,
            payload: PreparedPayload::Fmp4 {
                snapshot,
                active_tracks,
            },
        }])
    }

    #[cfg(windows)]
    fn zero_copy_clip(
        &self,
        ring: &Mutex<H264GopRingBuffer>,
        output_path: PathBuf,
        size: (u32, u32),
    ) -> Result<PreparedInstantClip, CaptureError> {
        let video = ring
            .lock()
            .unwrap()
            .snapshot()
            .map_err(|e| self.explain_empty(e))?;
        let start_chunk = frame_index_to_chunk_index(video.start_frame_index, video.fps);
        let end_chunk = frame_index_to_chunk_index(
            video.start_frame_index.saturating_add(video.total_frames),
            video.fps,
        );

        let mut audio_tracks: Vec<(String, PcmSnapshot)> = Vec::new();
        for (i, slot) in self.app_slots.iter().enumerate() {
            let snap = self.app_pcm_rings[i]
                .lock()
                .unwrap()
                .snapshot(start_chunk, end_chunk);
            if snap.is_audible() {
                let title = slot
                    .app
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|a| a.display_name.clone())
                    .unwrap_or_else(|| format!("App {}", i + 1));
                audio_tracks.push((title, snap));
            }
        }
        let mic_snap = self
            .mic_pcm_ring
            .lock()
            .unwrap()
            .snapshot(start_chunk, end_chunk);
        if mic_snap.is_audible() {
            audio_tracks.push(("Microphone".to_string(), mic_snap));
        }

        Ok(PreparedInstantClip {
            output_path,
            duration_secs: video.duration_secs,
            audio_track_labels: audio_tracks.iter().map(|(t, _)| t.clone()).collect(),
            size,
            payload: PreparedPayload::NvencZeroCopy {
                video,
                audio_tracks,
            },
        })
    }

    /// Starts manual recording (zero-copy streams Annex-B + framed PCM logs; fallback tees fMP4).
    pub fn start_manual_recording(&mut self, settings: &AppSettings) -> Result<(), CaptureError> {
        if self.session.is_none() {
            self.start_buffering(settings)?;
        }
        Self::validate_transition(self.state, CaptureState::Recording)?;
        if self.waiting_for_game.load(Ordering::Relaxed) {
            return Err(CaptureError::NoGame);
        }

        // Reset per-manual-recording audio activity flags
        self.mic_slot.active_in_manual.store(false, Ordering::Relaxed);
        for slot in &self.app_slots {
            slot.active_in_manual.store(false, Ordering::Relaxed);
        }

        let clip_dir = settings
            .ensure_clip_folder()
            .map_err(|e| CaptureError::Io(std::io::Error::other(e.to_string())))?;
        let final_path = unique_clip_path(&clip_dir, "Rec");
        let stamp = final_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Rec")
            .to_string();

        #[cfg(windows)]
        if self.session.as_ref().map(|s| s.is_zero_copy).unwrap_or(false) {
            let fps = self
                .session
                .as_ref()
                .map(|s| s.fps)
                .unwrap_or(settings.fps);
            let mic_log_path = clip_dir.join(format!(".{stamp}.mic.fpcm.tmp"));
            let mut app_log_paths = Vec::with_capacity(MAX_APP_AUDIO_SLOTS);
            let mut app_files = Vec::with_capacity(MAX_APP_AUDIO_SLOTS);
            let mut cleanup = crate::sys::TempFileGuard::new();

            // Create all temp files before arming any sinks so partial I/O errors leave no orphans
            let main_label = self.main_output.as_ref().and_then(|o| o.label.clone());
            let mut targets = vec![(main_label, self.main_size(settings))];
            targets.extend(
                self.extra_videos
                    .iter()
                    .map(|e| (e.output.label.clone(), e.output.size)),
            );
            let mut videos = Vec::with_capacity(targets.len());
            let mut vid_files = Vec::with_capacity(targets.len());
            for (label, size) in targets {
                let final_path = labeled_path(&final_path, label.as_deref());
                let name = final_path.file_stem().unwrap_or_default().to_string_lossy();
                let h264_path = clip_dir.join(format!(".{name}.h264.tmp"));
                vid_files.push(File::create(&h264_path)?);
                cleanup.track(h264_path.clone());
                videos.push(ManualVideo {
                    h264_path,
                    final_path,
                    size,
                });
            }
            let mic_file = File::create(&mic_log_path)?;
            cleanup.track(mic_log_path.clone());
            for i in 0..MAX_APP_AUDIO_SLOTS {
                let p = clip_dir.join(format!(".{stamp}.app{i}.fpcm.tmp"));
                let f = File::create(&p)?;
                cleanup.track(p.clone());
                app_log_paths.push(p);
                app_files.push(f);
            }

            let extra_sinks = self.extra_videos.iter().map(|e| &e.manual_sink);
            let sinks = std::iter::once(&self.manual_video_sink).chain(extra_sinks);
            for (sink, vid_file) in sinks.zip(vid_files) {
                *sink.lock().unwrap() = Some(video::ManualVideoSink {
                    file: std::io::BufWriter::with_capacity(512 * 1024, vid_file),
                    started_idr: false,
                    start_frame_index: 0,
                    frame_count: 0,
                    gop_count: 0,
                    write_error: None,
                });
            }
            *self.manual_mic_sink.lock().unwrap() = Some(audio::ManualAudioSink {
                file: std::io::BufWriter::with_capacity(64 * 1024, mic_file),
                has_audio: false,
                write_error: None,
            });
            for (i, f) in app_files.into_iter().enumerate() {
                *self.manual_app_sinks[i].lock().unwrap() = Some(audio::ManualAudioSink {
                    file: std::io::BufWriter::with_capacity(64 * 1024, f),
                    has_audio: false,
                    write_error: None,
                });
            }
            cleanup.disarm();
            self.force_manual_idr.store(true, Ordering::Release);
            for extra in &self.extra_videos {
                extra.force_idr.store(true, Ordering::Release);
            }
            self.manual_nvenc_meta = Some(ManualNvencMeta {
                videos,
                mic_log_path,
                app_log_paths,
                fps,
                started_at: Instant::now(),
            });
            self.state = CaptureState::Recording;
            return Ok(());
        }

        let temp_path = clip_dir.join(format!(".{stamp}.fmp4.tmp"));

        let init_opt = {
            let rb = self.ring_buffer.lock().unwrap();
            rb.has_init().then(|| rb.init_segment().to_vec())
        };

        let file = File::create(&temp_path)?;
        let mut writer = std::io::BufWriter::with_capacity(512 * 1024, file);
        let wrote_init = if let Some(init_bytes) = init_opt {
            writer.write_all(&init_bytes)?;
            true
        } else {
            false
        };
        *self.manual_tee.lock().unwrap() = Some(ManualTeeState {
            temp_path,
            final_path,
            file: writer,
            wrote_init,
            started_at: Instant::now(),
            fragment_count: 0,
            write_error: None,
        });
        self.state = CaptureState::Recording;
        Ok(())
    }

    /// Detaches manual recording sinks and switches back to `Buffering` so callers can release
    /// the `CaptureEngine` mutex before expanding WAVs and running FFmpeg.
    pub fn prepare_stop_manual_recording(&mut self) -> Result<PreparedManualStop, CaptureError> {
        Self::validate_transition(self.state, CaptureState::Buffering)?;

        #[cfg(windows)]
        if let Some(meta) = self.manual_nvenc_meta.take() {
            self.state = CaptureState::Buffering;
            let mut vid_sinks = vec![self.manual_video_sink.lock().unwrap().take()];
            for extra in &self.extra_videos {
                vid_sinks.push(extra.manual_sink.lock().unwrap().take());
            }
            let mic_sink = self.manual_mic_sink.lock().unwrap().take();
            let mut app_sinks = Vec::with_capacity(MAX_APP_AUDIO_SLOTS);
            for s in &self.manual_app_sinks {
                app_sinks.push(s.lock().unwrap().take());
            }
            let mut app_titles = Vec::with_capacity(MAX_APP_AUDIO_SLOTS);
            for i in 0..MAX_APP_AUDIO_SLOTS {
                let title = self.app_slots[i]
                    .app
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|a| a.display_name.clone())
                    .unwrap_or_else(|| format!("App {}", i + 1));
                app_titles.push(title);
            }
            return Ok(PreparedManualStop(PreparedManualStopInner::NvencZeroCopy {
                meta,
                vid_sinks,
                mic_sink,
                app_sinks,
                app_titles,
            }));
        }

        let tee = self
            .manual_tee
            .lock()
            .unwrap()
            .take()
            .ok_or(CaptureError::NotRunning)?;
        self.state = CaptureState::Buffering;
        let active_tracks = self.collect_active_audio_tracks(None);
        let size = self.main_output.as_ref().map_or((1920, 1080), |o| o.size);
        Ok(PreparedManualStop(PreparedManualStopInner::LegacyFmp4 {
            tee,
            active_tracks,
            size,
        }))
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Server-side overlapped Windows Named Pipe writer supporting cancellable connect and
/// proper overlapped `WriteFile` + `GetOverlappedResult` I/O (never passing `lpOverlapped = NULL`
/// to a `FILE_FLAG_OVERLAPPED` handle).
#[cfg(windows)]
pub(crate) struct OverlappedPipeWriter {
    handle: windows::Win32::Foundation::HANDLE,
    event: windows::Win32::Foundation::HANDLE,
    stop_flag: Arc<AtomicBool>,
}

#[cfg(windows)]
impl Drop for OverlappedPipeWriter {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
impl std::io::Write for OverlappedPipeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use windows::Win32::Foundation::{ERROR_IO_PENDING, WAIT_OBJECT_0};
        use windows::Win32::Storage::FileSystem::WriteFile;
        use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
        use windows::Win32::System::Threading::{ResetEvent, WaitForSingleObject};

        if buf.is_empty() {
            return Ok(0);
        }
        if self.stop_flag.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stopped",
            ));
        }

        unsafe {
            let _ = ResetEvent(self.event);
            let mut overlapped = OVERLAPPED {
                hEvent: self.event,
                ..Default::default()
            };
            let mut written: u32 = 0;

            match WriteFile(self.handle, Some(buf), Some(&mut written), Some(&mut overlapped)) {
                Ok(()) => {
                    if written == 0 {
                        let mut transferred: u32 = 0;
                        if GetOverlappedResult(self.handle, &overlapped, &mut transferred, false)
                            .is_ok()
                            && transferred > 0
                        {
                            written = transferred;
                        }
                    }
                    Ok(written as usize)
                }
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    loop {
                        if WaitForSingleObject(self.event, 50) == WAIT_OBJECT_0 {
                            let mut transferred: u32 = 0;
                            GetOverlappedResult(self.handle, &overlapped, &mut transferred, true)
                                .map_err(|ge| std::io::Error::other(ge.to_string()))?;
                            return Ok(transferred as usize);
                        }
                        if self.stop_flag.load(Ordering::Relaxed) {
                            let _ = CancelIo(self.handle);
                            let mut transferred: u32 = 0;
                            let _ =
                                GetOverlappedResult(self.handle, &overlapped, &mut transferred, true);
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::BrokenPipe,
                                "stopped during pipe write",
                            ));
                        }
                    }
                }
                Err(e) => Err(std::io::Error::other(e.to_string())),
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Creates a server-side Windows Named Pipe (`PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED`)
/// and waits cancellably for FFmpeg to connect so `stop()` can NEVER deadlock on `ConnectNamedPipe`.
/// Per-thread Windows high-resolution waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`)
/// providing sub-millisecond CFR pacing without raising the global system timer frequency.
/// Falls back cleanly to `std::thread::sleep` when unavailable.
pub(crate) struct HighResTimer {
    #[cfg(windows)]
    handle: Option<windows::Win32::Foundation::HANDLE>,
}

impl HighResTimer {
    pub(crate) fn new() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::{
                CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                SYNCHRONIZATION_SYNCHRONIZE, TIMER_MODIFY_STATE,
            };
            let access = TIMER_MODIFY_STATE.0 | SYNCHRONIZATION_SYNCHRONIZE.0;
            let handle = unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    access,
                )
                .ok()
            };
            Self { handle }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }

    pub(crate) fn sleep_for(&self, dur: Duration) {
        if dur < Duration::from_nanos(100) {
            return;
        }
        #[cfg(windows)]
        if let Some(h) = self.handle {
            use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject, INFINITE};
            let ticks_100ns = -((dur.as_nanos() / 100).max(1) as i64);
            let ok = unsafe {
                SetWaitableTimer(h, &ticks_100ns, 0, None, None, false).is_ok()
            };
            if ok {
                unsafe {
                    let _ = WaitForSingleObject(h, INFINITE);
                }
                return;
            }
        }
        std::thread::sleep(dur);
    }
}

#[cfg(windows)]
impl Drop for HighResTimer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn create_and_connect_named_pipe(
    pipe_name: &str,
    stop_flag: &Arc<AtomicBool>,
    out_buffer_bytes: u32,
) -> std::io::Result<OverlappedPipeWriter> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_OUTBOUND};
    use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle = CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            out_buffer_bytes,
            0,
            0,
            None,
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }

        let event = match CreateEventW(None, true, false, None) {
            Ok(ev) => ev,
            Err(e) => {
                let _ = CloseHandle(handle);
                return Err(std::io::Error::other(e.to_string()));
            }
        };

        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };

        let connect_res = ConnectNamedPipe(handle, Some(&mut overlapped));
        match connect_res {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                let mut connected = false;
                while !stop_flag.load(Ordering::Relaxed) {
                    if WaitForSingleObject(event, 50) == WAIT_OBJECT_0 {
                        let mut transferred: u32 = 0;
                        let _ = GetOverlappedResult(handle, &overlapped, &mut transferred, true);
                        connected = true;
                        break;
                    }
                }
                if !connected {
                    let _ = CancelIo(handle);
                    let mut transferred: u32 = 0;
                    // Drain pending I/O completion before `overlapped` leaves the stack
                    let _ = GetOverlappedResult(handle, &overlapped, &mut transferred, true);
                    let _ = CloseHandle(event);
                    let _ = CloseHandle(handle);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "stopped while waiting for pipe client",
                    ));
                }
            }
            Err(e) => {
                let _ = CloseHandle(event);
                let _ = CloseHandle(handle);
                return Err(std::io::Error::other(e.to_string()));
            }
        }

        Ok(OverlappedPipeWriter {
            handle,
            event,
            stop_flag: Arc::clone(stop_flag),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_background_apps_get_tracks_but_launchers_do_not() {
        let proc_entry = |pid, parent_pid, exe: &str| ProcessEntry {
            pid,
            parent_pid,
            exe_name: exe.into(),
        };
        let procs = vec![
            proc_entry(10, 1, "Spotify.exe"),
            proc_entry(20, 1, "EpicGamesLauncher.exe"),
            proc_entry(30, 1, "SomeLauncher.exe"),
            proc_entry(31, 30, "helper.exe"),
            proc_entry(32, 31, "Game.exe"),
        ];
        let session = |exe: &str, root_pid| DiscoveredAudioApp {
            exe_lower: exe.into(),
            display_name: exe.into(),
            root_pid,
            is_active: true,
            priority: false,
        };
        let kept: Vec<String> = select_recordable_apps(
            vec![
                session("spotify.exe", 10),
                session("epicgameslauncher.exe", 20),
                session("somelauncher.exe", 30),
                session("game.exe", 32),
            ],
            &procs,
        )
        .into_iter()
        .map(|d| d.exe_lower)
        .collect();
        assert_eq!(kept, ["spotify.exe", "game.exe"]);
    }

    #[test]
    fn test_video_buffer_budget_never_shortens_the_clip() {
        let settings = AppSettings {
            bitrate_kbps: 100_000,
            replay_buffer_secs: 900,
            ..Default::default()
        };
        let full_clip_bytes = 100_000usize * 1000 / 8 * 900;
        assert!(video_buffer_budget(&settings) > full_clip_bytes);
        assert!(total_ram_bytes() > 0);
    }

    #[test]
    fn test_capture_state_machine_transitions() {
        assert!(CaptureEngine::validate_transition(CaptureState::Idle, CaptureState::Buffering).is_ok());
        assert!(CaptureEngine::validate_transition(CaptureState::Buffering, CaptureState::Recording).is_ok());
        assert!(CaptureEngine::validate_transition(CaptureState::Recording, CaptureState::Buffering).is_ok());
        assert!(CaptureEngine::validate_transition(CaptureState::Buffering, CaptureState::Idle).is_ok());
        assert!(CaptureEngine::validate_transition(CaptureState::Idle, CaptureState::Idle).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn test_overlapped_pipe_writer_roundtrip_and_cancel() {
        // 1) Cancellation without client must return promptly without deadlocking
        let cancel_pipe = format!(r"\\.\pipe\quickclipping_test_cancel_{}", Uuid::new_v4().simple());
        let sf = Arc::new(AtomicBool::new(false));
        let sf_trigger = Arc::clone(&sf);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            sf_trigger.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let res = create_and_connect_named_pipe(&cancel_pipe, &sf, 64 * 1024);
        t.join().unwrap();
        assert!(res.is_err());
        assert!(start.elapsed() < Duration::from_secs(2));

        // 2) Overlapped write_all round-trip with a real client reader
        let rw_pipe = format!(r"\\.\pipe\quickclipping_test_rw_{}", Uuid::new_v4().simple());
        let rw_pipe_client = rw_pipe.clone();
        let sf2 = Arc::new(AtomicBool::new(false));
        let sf2_srv = Arc::clone(&sf2);

        let server = std::thread::spawn(move || {
            let mut writer = create_and_connect_named_pipe(&rw_pipe, &sf2_srv, 64 * 1024).unwrap();
            writer.write_all(b"QuickClipping-NV12-Payload").unwrap();
        });

        std::thread::sleep(Duration::from_millis(40));
        let mut client = File::open(&rw_pipe_client).unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).unwrap();
        server.join().unwrap();
        assert_eq!(&buf, b"QuickClipping-NV12-Payload");
    }

    #[cfg(windows)]
    #[test]
    fn test_start_and_stop_buffering_exits_cleanly() {
        let mut engine = CaptureEngine::new();
        let settings = AppSettings::default();
        engine.start_buffering(&settings).unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        let t0 = Instant::now();
        engine.stop();
        let elapsed = t0.elapsed();
        eprintln!("stop() finished in {:?}", elapsed);
        assert!(elapsed < Duration::from_secs(3), "stop() took {:?}", elapsed);
    }
}
