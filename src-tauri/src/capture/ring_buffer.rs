use std::collections::VecDeque;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use thiserror::Error;

static REMUX_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum RingBufferError {
    #[error("Replay buffer is empty (no keyframe fragments captured yet)")]
    EmptyBuffer,
    #[error("Malformed MP4 box header (size={0})")]
    MalformedBox(u64),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("FFmpeg remux failed: {0}")]
    RemuxFailed(String),
}

#[derive(Debug, Clone)]
pub struct GopFragment {
    pub bytes: Arc<[u8]>,
    pub duration_secs: f64,
}

#[derive(Debug, Clone)]
pub struct RingBufferSnapshot {
    pub init_segment: Vec<u8>,
    pub fragments: Vec<Arc<[u8]>>,
    pub duration_secs: f64,
}

#[derive(Debug, Clone)]
pub struct RemuxAudioTrack {
    pub input_index: usize,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct FlushResult {
    pub output_path: PathBuf,
    pub duration_secs: f64,
    pub fragment_count: usize,
    pub bytes_written: u64,
    pub audio_track_labels: Vec<String>,
}

/// Pure-Rust fragmented-MP4 GOP ring buffer.
///
/// Retains the initial `ftyp` + `moov` initialization segment permanently (never evicted),
/// while rotating `moof` + `mdat` GOP chunks in a bounded `VecDeque` capped by both
/// `max_duration_secs` and `max_bytes`.
pub struct GopRingBuffer {
    init_segment: Vec<u8>,
    has_ftyp: bool,
    has_moov: bool,
    fragments: VecDeque<GopFragment>,
    total_fragment_bytes: usize,
    total_duration_secs: f64,
    max_duration_secs: f64,
    max_bytes: usize,
    default_fragment_secs: f64,
    // Incremental box assembly state
    pending_stream: Vec<u8>,
    pending_fragment: Vec<u8>,
    in_fragment: bool,
}

impl GopRingBuffer {
    pub fn new(max_duration_secs: f64, max_bytes: usize, default_fragment_secs: f64) -> Self {
        Self {
            init_segment: Vec::new(),
            has_ftyp: false,
            has_moov: false,
            fragments: VecDeque::new(),
            total_fragment_bytes: 0,
            total_duration_secs: 0.0,
            max_duration_secs: max_duration_secs.max(2.0),
            max_bytes: max_bytes.max(1024),
            default_fragment_secs: default_fragment_secs.max(0.5),
            pending_stream: Vec::new(),
            pending_fragment: Vec::new(),
            in_fragment: false,
        }
    }

    pub fn update_limits(&mut self, max_duration_secs: f64, max_bytes: usize) {
        self.max_duration_secs = max_duration_secs.max(2.0);
        self.max_bytes = max_bytes.max(1024);
        self.evict_excess();
    }

    pub fn clear(&mut self) {
        self.init_segment.clear();
        self.has_ftyp = false;
        self.has_moov = false;
        self.fragments.clear();
        self.total_fragment_bytes = 0;
        self.total_duration_secs = 0.0;
        self.pending_stream.clear();
        self.pending_fragment.clear();
        self.in_fragment = false;
    }

    pub fn has_init(&self) -> bool {
        self.has_ftyp && self.has_moov
    }

    pub fn init_segment(&self) -> &[u8] {
        &self.init_segment
    }

    pub fn fragment_count(&self) -> usize {
        self.fragments.len()
    }

    pub fn buffered_duration_secs(&self) -> f64 {
        self.total_duration_secs
    }

    pub fn buffered_bytes(&self) -> usize {
        self.init_segment.len() + self.total_fragment_bytes
    }

    /// Feeds raw bytes from FFmpeg's fragmented MP4 stdout stream.
    /// Returns the list of newly completed `moof+mdat` fragments (useful for teeing to manual recording).
    pub fn push_stream_bytes(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>, RingBufferError> {
        self.push_stream_bytes_with_tee(data, true)
    }

    /// Like `push_stream_bytes`, but skips cloning completed fragments when `tee_active` is false.
    pub fn push_stream_bytes_with_tee(
        &mut self,
        data: &[u8],
        tee_active: bool,
    ) -> Result<Vec<Vec<u8>>, RingBufferError> {
        self.pending_stream.extend_from_slice(data);
        let mut completed_for_tee = Vec::new();

        loop {
            if self.pending_stream.len() < 8 {
                break;
            }
            let size32 = u32::from_be_bytes([
                self.pending_stream[0],
                self.pending_stream[1],
                self.pending_stream[2],
                self.pending_stream[3],
            ]) as u64;
            let fourcc = [
                self.pending_stream[4],
                self.pending_stream[5],
                self.pending_stream[6],
                self.pending_stream[7],
            ];

            let box_size = if size32 == 1 {
                if self.pending_stream.len() < 16 {
                    break;
                }
                u64::from_be_bytes([
                    self.pending_stream[8],
                    self.pending_stream[9],
                    self.pending_stream[10],
                    self.pending_stream[11],
                    self.pending_stream[12],
                    self.pending_stream[13],
                    self.pending_stream[14],
                    self.pending_stream[15],
                ])
            } else {
                size32
            };

            let max_allowed_box = (self.max_bytes.saturating_mul(2)).max(64 * 1024 * 1024) as u64;
            if box_size < 8 || box_size > max_allowed_box {
                return Err(RingBufferError::MalformedBox(box_size));
            }
            let Ok(box_size_usize) = usize::try_from(box_size) else {
                return Err(RingBufferError::MalformedBox(box_size));
            };
            if self.pending_stream.len() < box_size_usize {
                break;
            }

            let mp4_box: Vec<u8> = self.pending_stream.drain(..box_size_usize).collect();
            match &fourcc {
                b"ftyp" => {
                    if !self.has_ftyp {
                        self.init_segment.extend_from_slice(&mp4_box);
                        self.has_ftyp = true;
                    }
                }
                b"moov" => {
                    if !self.has_moov {
                        self.init_segment.extend_from_slice(&mp4_box);
                        self.has_moov = true;
                    }
                }
                b"moof" => {
                    if self.in_fragment && !self.pending_fragment.is_empty() {
                        let finished = std::mem::take(&mut self.pending_fragment);
                        if tee_active {
                            completed_for_tee.push(finished.clone());
                        }
                        self.push_completed_fragment(finished, self.default_fragment_secs);
                    }
                    self.pending_fragment.extend_from_slice(&mp4_box);
                    self.in_fragment = true;
                }
                b"mdat" => {
                    if self.in_fragment {
                        self.pending_fragment.extend_from_slice(&mp4_box);
                        let finished = std::mem::take(&mut self.pending_fragment);
                        self.in_fragment = false;
                        if tee_active {
                            completed_for_tee.push(finished.clone());
                        }
                        self.push_completed_fragment(finished, self.default_fragment_secs);
                    }
                }
                _ => {
                    // Metadata/free/styp/sidx boxes: attach to init if before first moof, else current fragment
                    if !self.has_moov {
                        self.init_segment.extend_from_slice(&mp4_box);
                    } else if self.in_fragment {
                        self.pending_fragment.extend_from_slice(&mp4_box);
                    }
                }
            }
        }

        Ok(completed_for_tee)
    }

    fn push_completed_fragment(&mut self, bytes: Vec<u8>, duration_secs: f64) {
        self.total_fragment_bytes += bytes.len();
        self.total_duration_secs += duration_secs;
        self.fragments.push_back(GopFragment {
            bytes: Arc::from(bytes),
            duration_secs,
        });
        self.evict_excess();
    }

    fn evict_excess(&mut self) {
        while self.fragments.len() > 1
            && (self.total_duration_secs > self.max_duration_secs
                || self.total_fragment_bytes > self.max_bytes)
        {
            if let Some(old) = self.fragments.pop_front() {
                self.total_fragment_bytes = self.total_fragment_bytes.saturating_sub(old.bytes.len());
                self.total_duration_secs = (self.total_duration_secs - old.duration_secs).max(0.0);
            }
        }
    }

    /// Zero-copy snapshot of `ftyp+moov` plus `Arc` handles to all surviving GOP fragments.
    /// Completes in microseconds without copying hundreds of megabytes under the ring-buffer lock.
    pub fn snapshot_fragments(&self) -> Result<RingBufferSnapshot, RingBufferError> {
        if !self.has_init() || self.fragments.is_empty() {
            return Err(RingBufferError::EmptyBuffer);
        }
        Ok(RingBufferSnapshot {
            init_segment: self.init_segment.clone(),
            fragments: self.fragments.iter().map(|f| Arc::clone(&f.bytes)).collect(),
            duration_secs: self.total_duration_secs,
        })
    }

    /// Snapshots `ftyp+moov` followed by all surviving GOP fragments (always starting at an IDR `moof`).
    pub fn snapshot_bytes(&self) -> Result<(Vec<u8>, f64, usize), RingBufferError> {
        if !self.has_init() || self.fragments.is_empty() {
            return Err(RingBufferError::EmptyBuffer);
        }
        let mut out = Vec::with_capacity(self.init_segment.len() + self.total_fragment_bytes);
        out.extend_from_slice(&self.init_segment);
        for frag in &self.fragments {
            out.extend_from_slice(&frag.bytes);
        }
        Ok((out, self.total_duration_secs, self.fragments.len()))
    }

}

enum RemuxInput<'a> {
    Bytes(&'a [u8]),
    Fragments(&'a RingBufferSnapshot),
    File(&'a Path),
}

fn append_remux_map_args(cmd: &mut Command, audio_tracks: Option<&[RemuxAudioTrack]>) {
    if let Some(tracks) = audio_tracks {
        cmd.args(["-map", "0:v"]);
        for (out_idx, trk) in tracks.iter().enumerate() {
            cmd.args(["-map", &format!("0:a:{}", trk.input_index)]);
            cmd.args([
                &format!("-metadata:s:a:{out_idx}"),
                &format!("title={}", trk.title),
            ]);
        }
    } else {
        cmd.args(["-map", "0"]);
    }
}

fn is_moov_too_small_error(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    text.contains("reserved_moov_size") || text.contains("moov_size") && text.contains("too small")
}

fn format_ffmpeg_failure(stderr: &[u8], status: std::process::ExitStatus) -> String {
    let text = String::from_utf8_lossy(stderr).trim().to_string();
    if text.is_empty() {
        format!("ffmpeg exited with {status}")
    } else {
        text
    }
}

fn wait_child_cancellable(
    child: &mut std::process::Child,
    cancel_flag: Option<&AtomicBool>,
) -> std::io::Result<std::process::ExitStatus> {
    let Some(flag) = cancel_flag else {
        return child.wait();
    };
    loop {
        if flag.load(Ordering::Acquire) {
            let _ = child.kill();
            return child.wait();
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    }
}

fn run_remux_pass(
    ffmpeg_exe: &Path,
    input: &RemuxInput<'_>,
    tmp_path: &Path,
    audio_tracks: Option<&[RemuxAudioTrack]>,
    moov_size_bytes: Option<u64>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<std::process::Output, RingBufferError> {
    let mut cmd = if cancel_flag.is_some() {
        crate::sys::hidden_command(ffmpeg_exe)
    } else {
        crate::sys::hidden_command_normal_priority(ffmpeg_exe)
    };
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-f", "mp4", "-i"]);
    match input {
        RemuxInput::Bytes(_) | RemuxInput::Fragments(_) => {
            cmd.arg("pipe:0");
        }
        RemuxInput::File(path) => {
            cmd.arg(path);
        }
    }
    append_remux_map_args(&mut cmd, audio_tracks);
    cmd.args(["-c", "copy"]);
    if let Some(moov_size) = moov_size_bytes {
        // Pre-reserve moov space at byte 0 so FFmpeg writes mdat ONCE sequentially and
        // patches moov in-place (eliminating the full-file second-pass +faststart copy).
        cmd.args(["-moov_size", &moov_size.to_string()]);
    } else {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.args(["-f", "mp4"]).arg(tmp_path).stderr(Stdio::piped());

    let (status, stderr, write_err) = match input {
        RemuxInput::Bytes(bytes) => {
            let mut child = crate::sys::spawn_managed(cmd.stdin(Stdio::piped()))?;
            let stdin = child.stdin.take();
            let stderr_pipe = child.stderr.take();
            let (stderr_buf, write_err, status) = std::thread::scope(|s| {
                let stderr_handle = s.spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(mut err) = stderr_pipe {
                        let _ = err.read_to_end(&mut buf);
                    }
                    buf
                });
                let w_err = if let Some(stdin) = stdin {
                    let mut writer = BufWriter::with_capacity(1024 * 1024, stdin);
                    let mut res = Ok(());
                    for chunk in bytes.chunks(256 * 1024) {
                        if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                            break;
                        }
                        res = writer.write_all(chunk);
                        if res.is_err() {
                            break;
                        }
                    }
                    if res.is_ok() && !cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                        res = writer.flush();
                    }
                    res.err()
                } else {
                    None
                };
                let status = wait_child_cancellable(&mut child, cancel_flag);
                let buf = stderr_handle.join().unwrap_or_default();
                (buf, w_err, status)
            });
            (status?, stderr_buf, write_err)
        }
        RemuxInput::Fragments(snap) => {
            let mut child = crate::sys::spawn_managed(cmd.stdin(Stdio::piped()))?;
            let stdin = child.stdin.take();
            let stderr_pipe = child.stderr.take();
            let (stderr_buf, write_err, status) = std::thread::scope(|s| {
                let stderr_handle = s.spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(mut err) = stderr_pipe {
                        let _ = err.read_to_end(&mut buf);
                    }
                    buf
                });
                let w_err = if let Some(stdin) = stdin {
                    let mut writer = BufWriter::with_capacity(1024 * 1024, stdin);
                    let mut res = writer.write_all(&snap.init_segment);
                    if res.is_ok() {
                        for frag in &snap.fragments {
                            if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                                break;
                            }
                            res = writer.write_all(frag);
                            if res.is_err() {
                                break;
                            }
                        }
                    }
                    if res.is_ok() && !cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
                        res = writer.flush();
                    }
                    res.err()
                } else {
                    None
                };
                let status = wait_child_cancellable(&mut child, cancel_flag);
                let buf = stderr_handle.join().unwrap_or_default();
                (buf, w_err, status)
            });
            (status?, stderr_buf, write_err)
        }
        RemuxInput::File(_) => {
            let mut child = crate::sys::spawn_managed(&mut cmd)?;
            let stderr_pipe = child.stderr.take();
            let (stderr_buf, status) = std::thread::scope(|s| {
                let stderr_handle = s.spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(mut err) = stderr_pipe {
                        let _ = err.read_to_end(&mut buf);
                    }
                    buf
                });
                let status = wait_child_cancellable(&mut child, cancel_flag);
                let buf = stderr_handle.join().unwrap_or_default();
                (buf, status)
            });
            (status?, stderr_buf, None)
        }
    };
    if status.success() && !cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
        if let Some(err) = write_err {
            return Err(RingBufferError::Io(err));
        }
    }
    Ok(std::process::Output {
        status,
        stdout: Vec::new(),
        stderr,
    })
}

fn remux_fmp4_to_mp4_inner(
    ffmpeg_exe: &Path,
    input: RemuxInput<'_>,
    output_path: &Path,
    duration_secs: f64,
    fragment_count: usize,
    audio_tracks: Option<&[RemuxAudioTrack]>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<Option<FlushResult>, RingBufferError> {
    if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire))
        || (cancel_flag.is_some() && !output_path.exists())
    {
        return Ok(None);
    }
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = REMUX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = crate::sys::unique_temp_path(output_path, "remux", seq, "mp4");
    let mut tmp_guard = crate::sys::TempFileGuard::from_paths(vec![tmp_path.clone()]);

    // Reserve generous moov space for single-pass faststart.
    // Fall back to two-pass +faststart only if FFmpeg reports reserved_moov_size was too small.
    let moov_reserve = estimate_moov_reserve_bytes(
        duration_secs,
        audio_tracks.map(|t| t.len()).unwrap_or(2),
    );

    let mut output = run_remux_pass(
        ffmpeg_exe,
        &input,
        &tmp_path,
        audio_tracks,
        Some(moov_reserve),
        cancel_flag,
    )?;
    if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Ok(None);
    }
    if !output.status.success() && is_moov_too_small_error(&output.stderr) {
        let _ = std::fs::remove_file(&tmp_path);
        output = run_remux_pass(ffmpeg_exe, &input, &tmp_path, audio_tracks, None, cancel_flag)?;
        if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Ok(None);
        }
    }

    if !output.status.success() {
        return Err(RingBufferError::RemuxFailed(format_ffmpeg_failure(
            &output.stderr,
            output.status,
        )));
    }

    // Abort cleanly if cancelled or the user deleted the clip while remuxing in the background.
    if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire))
        || (cancel_flag.is_some() && !output_path.exists())
    {
        return Ok(None);
    }

    // Background swap uses a longer retry budget (up to ~3s) so transient WebView2/Explorer/AV
    // readers can release the newly written Stage 1 clip without failing the remux.
    let swap_res = if cancel_flag.is_some() {
        crate::sys::replace_file_atomically_cancellable(&tmp_path, output_path, 40, 75, cancel_flag)
    } else {
        crate::sys::replace_file_atomically(&tmp_path, output_path)
    };
    match swap_res {
        Ok(()) => {
            tmp_guard.disarm();
        }
        Err(e) if cancel_flag.is_some() && e.kind() == std::io::ErrorKind::Interrupted => {
            return Ok(None);
        }
        Err(e) => return Err(RingBufferError::Io(e)),
    }

    let bytes_written = std::fs::metadata(output_path)?.len();
    let audio_track_labels = audio_tracks
        .map(|tracks| tracks.iter().map(|t| t.title.clone()).collect())
        .unwrap_or_default();
    Ok(Some(FlushResult {
        output_path: output_path.to_path_buf(),
        duration_secs,
        fragment_count,
        bytes_written,
        audio_track_labels,
    }))
}

fn remux_fmp4_to_mp4(
    ffmpeg_exe: &Path,
    input: RemuxInput<'_>,
    output_path: &Path,
    duration_secs: f64,
    fragment_count: usize,
    audio_tracks: Option<&[RemuxAudioTrack]>,
) -> Result<FlushResult, RingBufferError> {
    remux_fmp4_to_mp4_inner(
        ffmpeg_exe,
        input,
        output_path,
        duration_secs,
        fragment_count,
        audio_tracks,
        None,
    )?
    .ok_or_else(|| RingBufferError::RemuxFailed("Remux cancelled".to_string()))
}

/// Writes a zero-copy `RingBufferSnapshot` directly to disk as a playable fragmented MP4
/// without spawning FFmpeg (used for Stage 1 of the two-stage instant save).
pub fn write_fmp4_fragments_to_file(
    snapshot: &RingBufferSnapshot,
    output_path: &Path,
) -> Result<FlushResult, RingBufferError> {
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = REMUX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = crate::sys::unique_temp_path(output_path, "raw", seq, "mp4");

    let write_res = (|| -> std::io::Result<u64> {
        let file = std::fs::File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);
        let mut total = snapshot.init_segment.len() as u64;
        writer.write_all(&snapshot.init_segment)?;
        for frag in &snapshot.fragments {
            writer.write_all(frag)?;
            total += frag.len() as u64;
        }
        writer.flush()?;
        drop(writer);
        Ok(total)
    })();

    let bytes_written = match write_res {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(RingBufferError::Io(e));
        }
    };

    if let Err(e) = crate::sys::replace_file_atomically(&tmp_path, output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(RingBufferError::Io(e));
    }

    Ok(FlushResult {
        output_path: output_path.to_path_buf(),
        duration_secs: snapshot.duration_secs,
        fragment_count: snapshot.fragments.len(),
        bytes_written,
        audio_track_labels: Vec::new(),
    })
}

/// Background-safe variant of `remux_fmp4_fragments_to_mp4`: reads straight from RAM and
/// aborts without replacing `output_path` if `cancel` is set or the clip was deleted.
pub fn remux_fmp4_fragments_to_mp4_cancellable(
    ffmpeg_exe: &Path,
    snapshot: &RingBufferSnapshot,
    output_path: &Path,
    audio_tracks: Option<&[RemuxAudioTrack]>,
    cancel: &AtomicBool,
) -> Result<Option<FlushResult>, RingBufferError> {
    remux_fmp4_to_mp4_inner(
        ffmpeg_exe,
        RemuxInput::Fragments(snapshot),
        output_path,
        snapshot.duration_secs,
        snapshot.fragments.len(),
        audio_tracks,
        Some(cancel),
    )
}

/// Remuxes a zero-copy `RingBufferSnapshot` directly into a single-pass faststart MP4 atomically.
pub fn remux_fmp4_fragments_to_mp4(
    ffmpeg_exe: &Path,
    snapshot: &RingBufferSnapshot,
    output_path: &Path,
    audio_tracks: Option<&[RemuxAudioTrack]>,
) -> Result<FlushResult, RingBufferError> {
    remux_fmp4_to_mp4(
        ffmpeg_exe,
        RemuxInput::Fragments(snapshot),
        output_path,
        snapshot.duration_secs,
        snapshot.fragments.len(),
        audio_tracks,
    )
}

/// Remuxes fragmented MP4 bytes (`init + moof/mdat`) into a clean zero-PTS `+faststart` MP4 atomically.
pub fn remux_fmp4_bytes_to_mp4(
    ffmpeg_exe: &Path,
    fmp4_bytes: &[u8],
    output_path: &Path,
    duration_secs: f64,
    fragment_count: usize,
    audio_tracks: Option<&[RemuxAudioTrack]>,
) -> Result<FlushResult, RingBufferError> {
    remux_fmp4_to_mp4(
        ffmpeg_exe,
        RemuxInput::Bytes(fmp4_bytes),
        output_path,
        duration_secs,
        fragment_count,
        audio_tracks,
    )
}

/// Remuxes a fragmented MP4 file on disk directly into a clean zero-PTS `+faststart` MP4 atomically
/// (avoids loading multi-GB manual recordings into RAM).
pub fn remux_fmp4_file_to_mp4(
    ffmpeg_exe: &Path,
    input_fmp4_path: &Path,
    output_path: &Path,
    duration_secs: f64,
    fragment_count: usize,
    audio_tracks: Option<&[RemuxAudioTrack]>,
) -> Result<FlushResult, RingBufferError> {
    remux_fmp4_to_mp4(
        ffmpeg_exe,
        RemuxInput::File(input_fmp4_path),
        output_path,
        duration_secs,
        fragment_count,
        audio_tracks,
    )
}

// ── Zero-Copy NVENC H.264 Annex-B GOP Ring Buffer & Save-Time Muxer ─────────

#[derive(Debug, Clone)]
pub struct H264Gop {
    pub bytes: Arc<[u8]>,
    pub start_frame_index: u64,
    pub frame_count: u32,
}

#[derive(Debug, Clone)]
pub struct H264GopSnapshot {
    pub gops: Vec<H264Gop>,
    pub start_frame_index: u64,
    pub total_frames: u64,
    pub fps: u32,
    pub duration_secs: f64,
}

/// Pure-Rust H.264 Annex-B GOP ring buffer for zero-copy NVENC capture.
///
/// Every GOP begins with an IDR frame (with SPS/PPS prepended via `repeatSPSPPS = 1`)
/// and tracks its exact CFR `start_frame_index` and `frame_count` so audio tracks
/// align with zero drift.
pub struct H264GopRingBuffer {
    gops: VecDeque<H264Gop>,
    total_gop_bytes: usize,
    total_gop_frames: u64,
    current_bytes: Vec<u8>,
    current_start_frame: u64,
    current_frame_count: u32,
    has_current: bool,
    fps: u32,
    max_duration_secs: f64,
    max_bytes: usize,
}

impl H264GopRingBuffer {
    pub fn new(fps: u32, max_duration_secs: f64, max_bytes: usize) -> Self {
        Self {
            gops: VecDeque::new(),
            total_gop_bytes: 0,
            total_gop_frames: 0,
            current_bytes: Vec::with_capacity(256 * 1024),
            current_start_frame: 0,
            current_frame_count: 0,
            has_current: false,
            fps: fps.max(15),
            max_duration_secs: max_duration_secs.max(2.0),
            max_bytes: max_bytes.max(64 * 1024),
        }
    }

    pub fn update_limits(&mut self, fps: u32, max_duration_secs: f64, max_bytes: usize) {
        self.fps = fps.max(15);
        self.max_duration_secs = max_duration_secs.max(2.0);
        self.max_bytes = max_bytes.max(64 * 1024);
        self.evict_old();
    }

    pub fn clear(&mut self) {
        self.gops.clear();
        self.total_gop_bytes = 0;
        self.total_gop_frames = 0;
        self.current_bytes.clear();
        self.current_start_frame = 0;
        self.current_frame_count = 0;
        self.has_current = false;
    }

    pub fn buffered_bytes(&self) -> usize {
        self.total_gop_bytes + self.current_bytes.len()
    }

    pub fn buffered_duration_secs(&self) -> f64 {
        let frames = self.total_gop_frames + (self.current_frame_count as u64);
        (frames as f64) / (self.fps as f64)
    }

    pub fn gop_count(&self) -> usize {
        self.gops.len() + usize::from(self.has_current && self.current_frame_count > 0)
    }

    /// Pushes one encoded Annex-B H.264 frame at exact CFR `frame_index`.
    pub fn push_frame(&mut self, frame_index: u64, bytes: &[u8], is_idr: bool) {
        if bytes.is_empty() {
            return;
        }
        if is_idr {
            if self.has_current && self.current_frame_count > 0 && !self.current_bytes.is_empty() {
                let gop_bytes: Arc<[u8]> = Arc::from(self.current_bytes.as_slice());
                self.total_gop_bytes += gop_bytes.len();
                self.total_gop_frames += self.current_frame_count as u64;
                self.gops.push_back(H264Gop {
                    bytes: gop_bytes,
                    start_frame_index: self.current_start_frame,
                    frame_count: self.current_frame_count,
                });
            }
            self.current_bytes.clear();
            self.current_bytes.extend_from_slice(bytes);
            self.current_start_frame = frame_index;
            self.current_frame_count = 1;
            self.has_current = true;
            self.evict_old();
        } else if self.has_current {
            self.current_bytes.extend_from_slice(bytes);
            self.current_frame_count = self.current_frame_count.saturating_add(1);
            self.evict_old();
        }
    }

    fn evict_old(&mut self) {
        let max_frames = (self.max_duration_secs * (self.fps as f64)).ceil() as u64;
        while let Some(front) = self.gops.front() {
            let cur_frames = self.total_gop_frames + (self.current_frame_count as u64);
            let cur_bytes = self.total_gop_bytes + self.current_bytes.len();
            let over_dur = cur_frames > max_frames
                && cur_frames.saturating_sub(front.frame_count as u64) >= (self.fps as u64);
            let over_bytes = cur_bytes > self.max_bytes;
            if over_dur || over_bytes {
                if let Some(popped) = self.gops.pop_front() {
                    self.total_gop_bytes = self.total_gop_bytes.saturating_sub(popped.bytes.len());
                    self.total_gop_frames =
                        self.total_gop_frames.saturating_sub(popped.frame_count as u64);
                }
            } else {
                break;
            }
        }
    }

    /// Captures a cheap `Arc`-cloned snapshot starting on an IDR boundary up to the latest frame.
    pub fn snapshot(&self) -> Result<H264GopSnapshot, RingBufferError> {
        let mut gops: Vec<H264Gop> = self.gops.iter().cloned().collect();
        if self.has_current && self.current_frame_count > 0 && !self.current_bytes.is_empty() {
            gops.push(H264Gop {
                bytes: Arc::from(self.current_bytes.as_slice()),
                start_frame_index: self.current_start_frame,
                frame_count: self.current_frame_count,
            });
        }
        let Some(first) = gops.first() else {
            return Err(RingBufferError::EmptyBuffer);
        };
        let start_frame_index = first.start_frame_index;
        let total_frames: u64 = gops.iter().map(|g| g.frame_count as u64).sum();
        let duration_secs = (total_frames as f64) / (self.fps as f64);
        Ok(H264GopSnapshot {
            gops,
            start_frame_index,
            total_frames,
            fps: self.fps,
            duration_secs,
        })
    }
}

pub(crate) fn estimate_moov_reserve_bytes(duration_secs: f64, audio_track_count: usize) -> u64 {
    let track_multiplier = audio_track_count.max(1) as u64;
    ((duration_secs.ceil().max(10.0) as u64) * (4_000 + track_multiplier * 1_500))
        .clamp(262_144, 67_108_864)
}

fn run_h264_mux_pass(
    ffmpeg_exe: &Path,
    h264_path: &Path,
    fps: u32,
    wav_tracks: &[(String, PathBuf)],
    tmp_mp4: &Path,
    moov_size_bytes: Option<u64>,
) -> Result<std::process::Output, RingBufferError> {
    let mut cmd = crate::sys::hidden_command_normal_priority(ffmpeg_exe);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-r",
        &fps.max(15).to_string(),
        "-f",
        "h264",
        "-i",
    ])
    .arg(h264_path);

    for (_, wav_path) in wav_tracks {
        cmd.arg("-i").arg(wav_path);
    }

    cmd.args(["-map", "0:v:0"]);
    for (idx, (title, _)) in wav_tracks.iter().enumerate() {
        cmd.args([
            "-map",
            &format!("{}:a:0", idx + 1),
            &format!("-metadata:s:a:{idx}"),
            &format!("title={title}"),
        ]);
    }

    cmd.args(["-c:v", "copy"]);
    if !wav_tracks.is_empty() {
        cmd.args(["-c:a", "aac", "-b:a", "128k"]);
    }
    cmd.args([
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
    ]);
    if let Some(moov_size) = moov_size_bytes {
        // Pre-reserve moov space at byte 0 so FFmpeg writes mdat ONCE sequentially and
        // patches moov in-place (eliminating the full-file second-pass +faststart copy).
        cmd.args(["-moov_size", &moov_size.to_string()]);
    } else {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.args(["-f", "mp4"]).arg(tmp_mp4);

    Ok(crate::sys::output_managed(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )?)
}

/// Muxes a raw H.264 Annex-B file and optional WAV audio tracks into a clean progressive
/// single-pass faststart BT.709 MP4 atomically, encoding AAC only for the supplied audible tracks.
pub fn mux_h264_file_and_wavs_to_mp4(
    ffmpeg_exe: &Path,
    h264_path: &Path,
    fps: u32,
    total_frames: u64,
    fragment_count: usize,
    wav_tracks: &[(String, PathBuf)],
    output_path: &Path,
) -> Result<FlushResult, RingBufferError> {
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = REMUX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_mp4 = crate::sys::unique_temp_path(output_path, "mux", seq, "mp4");
    let mut guard = crate::sys::TempFileGuard::new();
    guard.track(tmp_mp4.clone());

    let duration_secs = (total_frames as f64) / (fps.max(15) as f64);
    let moov_reserve = estimate_moov_reserve_bytes(duration_secs, wav_tracks.len());

    let mut out = run_h264_mux_pass(
        ffmpeg_exe,
        h264_path,
        fps,
        wav_tracks,
        &tmp_mp4,
        Some(moov_reserve),
    )?;
    if !out.status.success() && is_moov_too_small_error(&out.stderr) {
        let _ = std::fs::remove_file(&tmp_mp4);
        out = run_h264_mux_pass(ffmpeg_exe, h264_path, fps, wav_tracks, &tmp_mp4, None)?;
    }

    if !out.status.success() {
        return Err(RingBufferError::RemuxFailed(format_ffmpeg_failure(
            &out.stderr,
            out.status,
        )));
    }

    crate::sys::replace_file_atomically(&tmp_mp4, output_path)?;
    guard.disarm();

    let bytes_written = std::fs::metadata(output_path)?.len();
    Ok(FlushResult {
        output_path: output_path.to_path_buf(),
        duration_secs,
        fragment_count: fragment_count.max(1),
        bytes_written,
        audio_track_labels: wav_tracks.iter().map(|(t, _)| t.clone()).collect(),
    })
}

/// Writes an `H264GopSnapshot` + audible `PcmSnapshot` tracks to RAII-cleaned temp files
/// on the system temp directory (avoiding slow HDD staging contention) and runs a single
/// fast FFmpeg mux (`-c:v copy` + AAC on audible tracks only) at normal priority.
pub fn mux_h264_and_pcm_to_mp4(
    ffmpeg_exe: &Path,
    snapshot: &H264GopSnapshot,
    audio_tracks: &[(String, super::pcm_ring::PcmSnapshot)],
    output_path: &Path,
) -> Result<FlushResult, RingBufferError> {
    if snapshot.gops.is_empty() || snapshot.total_frames == 0 {
        return Err(RingBufferError::EmptyBuffer);
    }
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let seq = REMUX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let est_video_bytes: u64 = snapshot.gops.iter().map(|g| g.bytes.len() as u64).sum();
    let est_audio_bytes: u64 = audio_tracks
        .iter()
        .filter(|(_, s)| s.is_audible())
        .map(|(_, s)| s.total_chunks() * (super::audio::CHUNK_BYTES as u64))
        .sum();
    let required_bytes = est_video_bytes
        .saturating_add(est_audio_bytes)
        .saturating_add(32 * 1024 * 1024);
    let temp_dir = std::env::temp_dir();
    let base_dir = if crate::sys::has_free_disk_space(&temp_dir, required_bytes) {
        temp_dir
    } else {
        output_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(temp_dir)
    };
    let mut guard = crate::sys::TempFileGuard::new();

    let h264_path = base_dir.join(format!(".qc_vid_{pid}_{seq}.h264.tmp"));
    guard.track(h264_path.clone());
    {
        let mut w = BufWriter::with_capacity(512 * 1024, std::fs::File::create(&h264_path)?);
        for gop in &snapshot.gops {
            w.write_all(&gop.bytes)?;
        }
        w.flush()?;
    }

    let mut wav_tracks: Vec<(String, PathBuf)> = Vec::new();
    for (idx, (title, pcm_snap)) in audio_tracks.iter().enumerate() {
        if !pcm_snap.is_audible() {
            continue;
        }
        let wav_path = base_dir.join(format!(".qc_aud_{pid}_{seq}_{idx}.wav.tmp"));
        guard.track(wav_path.clone());
        super::pcm_ring::write_pcm_snapshot_to_wav(pcm_snap, &wav_path)?;
        wav_tracks.push((title.clone(), wav_path));
    }

    mux_h264_file_and_wavs_to_mp4(
        ffmpeg_exe,
        &h264_path,
        snapshot.fps,
        snapshot.total_frames,
        snapshot.gops.len(),
        &wav_tracks,
        output_path,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn make_fragment(id: u8, payload_len: usize) -> Vec<u8> {
        let mut out = make_box(b"moof", &[id; 16]);
        out.extend_from_slice(&make_box(b"mdat", &vec![id; payload_len]));
        out
    }

    #[test]
    fn test_ring_buffer_retains_ftyp_moov_init_after_eviction() {
        let mut rb = GopRingBuffer::new(6.0, 1024 * 1024, 2.0);
        let ftyp = make_box(b"ftyp", b"isomiso6");
        let moov = make_box(b"moov", b"headerdata");
        rb.push_stream_bytes(&ftyp).unwrap();
        rb.push_stream_bytes(&moov).unwrap();

        for i in 1..=6u8 {
            rb.push_stream_bytes(&make_fragment(i, 64)).unwrap();
        }

        assert!(rb.has_init());
        let expected_init = [ftyp.as_slice(), moov.as_slice()].concat();
        assert_eq!(rb.init_segment(), expected_init.as_slice());

        let (snap, dur, count) = rb.snapshot_bytes().unwrap();
        assert_eq!(count, 3); // 6s max / 2s per frag
        assert!((dur - 6.0).abs() < 1e-6);
        assert!(snap.starts_with(&expected_init));
    }

    #[test]
    fn test_ring_buffer_evicts_oldest_gop_and_flushes_at_keyframe_boundary() {
        let mut rb = GopRingBuffer::new(4.0, 1024 * 1024, 2.0);
        rb.push_stream_bytes(&make_box(b"ftyp", b"isom")).unwrap();
        rb.push_stream_bytes(&make_box(b"moov", b"moov")).unwrap();

        for i in 1..=4u8 {
            rb.push_stream_bytes(&make_fragment(i, 32)).unwrap();
        }

        let (snap, _, count) = rb.snapshot_bytes().unwrap();
        assert_eq!(count, 2);
        // After init segment, first surviving fragment must start with 'moof' and fragment id=3
        let init_len = rb.init_segment().len();
        assert_eq!(&snap[init_len + 4..init_len + 8], b"moof");
        assert_eq!(snap[init_len + 8], 3);
    }

    #[test]
    fn test_ring_buffer_enforces_max_bytes_cap() {
        // Each fragment is ~1532 bytes; cap at 4096 bytes -> at most 2 fragments kept
        let mut rb = GopRingBuffer::new(300.0, 4096, 2.0);
        rb.push_stream_bytes(&make_box(b"ftyp", b"isom")).unwrap();
        rb.push_stream_bytes(&make_box(b"moov", b"moov")).unwrap();

        for i in 1..=10u8 {
            rb.push_stream_bytes(&make_fragment(i, 1500)).unwrap();
        }

        assert!(rb.fragment_count() <= 2);
        assert!(rb.total_fragment_bytes <= 4096);
    }

    #[test]
    fn test_flush_empty_buffer_returns_error() {
        let rb = GopRingBuffer::new(30.0, 1024 * 1024, 2.0);
        assert!(matches!(rb.snapshot_bytes(), Err(RingBufferError::EmptyBuffer)));
        assert!(matches!(rb.snapshot_fragments(), Err(RingBufferError::EmptyBuffer)));
    }

    #[test]
    fn test_snapshot_fragments_matches_snapshot_bytes() {
        let mut rb = GopRingBuffer::new(30.0, 1024 * 1024, 2.0);
        rb.push_stream_bytes(&make_box(b"ftyp", b"isom")).unwrap();
        rb.push_stream_bytes(&make_box(b"moov", b"init")).unwrap();
        for i in 1..=3u8 {
            rb.push_stream_bytes(&make_fragment(i, 48)).unwrap();
        }

        let (bytes, dur_b, count_b) = rb.snapshot_bytes().unwrap();
        let snap = rb.snapshot_fragments().unwrap();
        assert_eq!(snap.fragments.len(), count_b);
        assert!((snap.duration_secs - dur_b).abs() < 1e-6);

        let mut reassembled = snap.init_segment.clone();
        for f in &snap.fragments {
            reassembled.extend_from_slice(f);
        }
        assert_eq!(reassembled, bytes);
    }

    #[test]
    fn test_box_parser_handles_partial_chunk_boundaries() {
        let mut rb = GopRingBuffer::new(10.0, 1024 * 1024, 2.0);
        let mut stream = Vec::new();
        stream.extend_from_slice(&make_box(b"ftyp", b"isom"));
        stream.extend_from_slice(&make_box(b"moov", b"moovdata"));
        stream.extend_from_slice(&make_fragment(7, 40));

        // Feed 3 bytes at a time across every box boundary
        for chunk in stream.chunks(3) {
            rb.push_stream_bytes(chunk).unwrap();
        }

        assert!(rb.has_init());
        assert_eq!(rb.fragment_count(), 1);
    }

    #[test]
    fn test_write_fmp4_fragments_to_file_matches_snapshot_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "quickclipping_raw_flush_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.join("clip.mp4");

        let mut rb = GopRingBuffer::new(10.0, 1024 * 1024, 2.0);
        rb.push_stream_bytes(&make_box(b"ftyp", b"isom")).unwrap();
        rb.push_stream_bytes(&make_box(b"moov", b"moovdata")).unwrap();
        rb.push_stream_bytes(&make_fragment(1, 32)).unwrap();
        rb.push_stream_bytes(&make_fragment(2, 64)).unwrap();

        let (expected, _, _) = rb.snapshot_bytes().unwrap();
        let snap = rb.snapshot_fragments().unwrap();
        let res = write_fmp4_fragments_to_file(&snap, &out).unwrap();
        let actual = std::fs::read(&out).unwrap();

        assert_eq!(res.bytes_written, expected.len() as u64);
        assert_eq!(actual, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_h264_gop_ring_evicts_oldest_and_starts_at_idr() {
        let mut rb = H264GopRingBuffer::new(60, 2.0, 10 * 1024 * 1024);
        // Leading P-frame before any IDR must be ignored
        rb.push_frame(0, b"\x00\x00\x00\x01\x41pframe", false);
        assert!(matches!(rb.snapshot(), Err(RingBufferError::EmptyBuffer)));

        // Push 6 GOPs of 30 frames (0.5s each = 3.0s total)
        for g in 0..6u64 {
            let base = g * 30;
            rb.push_frame(base, &[0, 0, 0, 1, 0x65, g as u8], true);
            for p in 1..30u64 {
                rb.push_frame(base + p, &[0, 0, 0, 1, 0x41, p as u8], false);
            }
        }

        let snap = rb.snapshot().unwrap();
        assert!(snap.total_frames <= 120);
        assert!(snap.start_frame_index >= 60);
        // First byte sequence of surviving GOP must be IDR NAL (0x65)
        assert_eq!(snap.gops[0].bytes[4], 0x65);
    }

    #[test]
    fn test_h264_gop_ring_keeps_15_minutes_at_120_fps() {
        let mut rb = H264GopRingBuffer::new(120, 900.0, 64 * 1024 * 1024);
        for frame in 0..(1_000 * 120u64) {
            rb.push_frame(frame, &[0u8; 64], frame % 60 == 0);
        }
        let snap = rb.snapshot().unwrap();
        assert!((snap.duration_secs - 900.0).abs() <= 1.0, "{}", snap.duration_secs);
        assert_eq!(snap.start_frame_index + snap.total_frames, 1_000 * 120);
    }

    #[test]
    fn test_h264_gop_ring_enforces_max_bytes() {
        let mut rb = H264GopRingBuffer::new(60, 300.0, 64 * 1024);
        let big = vec![0xAAu8; 20 * 1024];
        for g in 0..10u64 {
            rb.push_frame(g * 30, &big, true);
        }
        assert!(rb.buffered_bytes() <= 64 * 1024);
        assert!(rb.gop_count() <= 3);
    }

    #[cfg(windows)]
    #[test]
    fn test_mux_h264_and_pcm_to_mp4_produces_playable_clip() {
        use super::super::audio::CHUNK_BYTES;
        use super::super::nvenc::NvencSession;
        use super::super::pcm_ring::{frame_index_to_chunk_index, PcmRingBuffer};
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

        let ffmpeg = crate::sys::ffmpeg_exe();
        let ffprobe = crate::sys::ffprobe_exe();
        if !ffmpeg.exists() || !ffprobe.exists() || !super::super::nvenc::is_available() {
            return;
        }

        let (device, tex) = unsafe {
            let mut dev = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
            .unwrap();
            let dev = dev.unwrap();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 640,
                Height: 360,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            dev.CreateTexture2D(&desc, None, Some(&mut t)).unwrap();
            (dev, t.unwrap())
        };

        let mut enc = NvencSession::new(&device, &tex, 640, 360, 60, crate::capture::nvenc::EncodeQuality { cq: 24, max_kbps: 4_000 }, 30).unwrap();
        let mut h264_rb = H264GopRingBuffer::new(60, 10.0, 10 * 1024 * 1024);
        for f in 0..60u64 {
            let encoded = enc.encode_frame(f % 30 == 0, f as u32, f * 16_667).unwrap();
            h264_rb.push_frame(f, &encoded.bytes, encoded.is_idr);
        }

        let mut pcm = PcmRingBuffer::new(10.0);
        let tone = [0x10u8; CHUNK_BYTES];
        for c in 0..50u64 {
            pcm.push_chunk(c, &tone);
        }

        let snap = h264_rb.snapshot().unwrap();
        let start_c = frame_index_to_chunk_index(snap.start_frame_index, snap.fps);
        let end_c = frame_index_to_chunk_index(snap.start_frame_index + snap.total_frames, snap.fps);
        let pcm_snap = pcm.snapshot(start_c, end_c);

        let dir = tempfile::tempdir().unwrap();
        let out_mp4 = dir.path().join("nvenc_mux_test.mp4");
        let res = mux_h264_and_pcm_to_mp4(
            ffmpeg,
            &snap,
            &[("Deadlock".to_string(), pcm_snap)],
            &out_mp4,
        )
        .unwrap();

        assert!(out_mp4.exists());
        assert!(res.bytes_written > 1000);
        assert_eq!(res.audio_track_labels, vec!["Deadlock".to_string()]);

        let probe = crate::sys::hidden_command(ffprobe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_streams",
            ])
            .arg(&out_mp4)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&probe.stdout);
        let stderr = String::from_utf8_lossy(&probe.stderr);
        assert!(probe.status.success(), "ffprobe failed: {stderr}");
        assert!(stdout.contains("\"codec_name\": \"h264\""), "stdout={stdout}\nstderr={stderr}");
        assert!(stdout.contains("\"codec_name\": \"aac\""), "stdout={stdout}\nstderr={stderr}");
        assert!(stdout.contains("\"title\": \"Deadlock\""), "stdout={stdout}\nstderr={stderr}");
        assert!(stdout.contains("\"color_space\": \"bt709\""), "stdout={stdout}\nstderr={stderr}");

        // Verify single-pass faststart placed moov before mdat
        let mp4_bytes = std::fs::read(&out_mp4).unwrap();
        let mut pos = 0usize;
        let mut moov_pos = None;
        let mut mdat_pos = None;
        while pos + 8 <= mp4_bytes.len() {
            let size = u32::from_be_bytes([
                mp4_bytes[pos],
                mp4_bytes[pos + 1],
                mp4_bytes[pos + 2],
                mp4_bytes[pos + 3],
            ]) as usize;
            let fourcc = &mp4_bytes[pos + 4..pos + 8];
            if fourcc == b"moov" {
                moov_pos = Some(pos);
            } else if fourcc == b"mdat" {
                mdat_pos = Some(pos);
            }
            if size < 8 {
                break;
            }
            pos += size;
        }
        assert!(
            matches!((moov_pos, mdat_pos), (Some(moov), Some(mdat)) if moov < mdat),
            "expected moov before mdat: moov={moov_pos:?}, mdat={mdat_pos:?}"
        );
    }

    #[test]
    fn test_estimate_moov_reserve_bytes_clamps_properly() {
        assert_eq!(estimate_moov_reserve_bytes(1.0, 0), 262_144);
        assert!(estimate_moov_reserve_bytes(60.0, 2) >= 262_144);
        assert_eq!(estimate_moov_reserve_bytes(100_000.0, 8), 67_108_864);
    }

    #[test]
    fn test_is_moov_too_small_error_matches_only_moov_errors() {
        assert!(is_moov_too_small_error(b"[mp4] reserved_moov_size is too small"));
        assert!(!is_moov_too_small_error(b"No space left on device"));
        assert!(!is_moov_too_small_error(b"Invalid data found when processing input"));
    }
}
