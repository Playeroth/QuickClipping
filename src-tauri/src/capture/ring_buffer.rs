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

            if box_size < 8 {
                return Err(RingBufferError::MalformedBox(box_size));
            }
            let box_size_usize = box_size as usize;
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
                    self.pending_fragment.extend_from_slice(&mp4_box);
                    if self.in_fragment {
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

fn run_remux_pass(
    ffmpeg_exe: &Path,
    input: &RemuxInput<'_>,
    tmp_path: &Path,
    audio_tracks: Option<&[RemuxAudioTrack]>,
    moov_size_bytes: Option<u64>,
) -> Result<std::process::Output, RingBufferError> {
    let mut cmd = crate::sys::hidden_command(ffmpeg_exe);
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
            let mut child = cmd.stdin(Stdio::piped()).spawn()?;
            let stdin = child.stdin.take();
            let stderr_pipe = child.stderr.take();
            let (stderr_buf, write_err) = std::thread::scope(|s| {
                let stderr_handle = s.spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(mut err) = stderr_pipe {
                        let _ = err.read_to_end(&mut buf);
                    }
                    buf
                });
                let w_err = if let Some(stdin) = stdin {
                    let mut writer = BufWriter::with_capacity(1024 * 1024, stdin);
                    writer.write_all(bytes).and_then(|_| writer.flush()).err()
                } else {
                    None
                };
                let buf = stderr_handle.join().unwrap_or_default();
                (buf, w_err)
            });
            let status = child.wait()?;
            (status, stderr_buf, write_err)
        }
        RemuxInput::Fragments(snap) => {
            let mut child = cmd.stdin(Stdio::piped()).spawn()?;
            let stdin = child.stdin.take();
            let stderr_pipe = child.stderr.take();
            let (stderr_buf, write_err) = std::thread::scope(|s| {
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
                            res = writer.write_all(frag);
                            if res.is_err() {
                                break;
                            }
                        }
                    }
                    if res.is_ok() {
                        res = writer.flush();
                    }
                    res.err()
                } else {
                    None
                };
                let buf = stderr_handle.join().unwrap_or_default();
                (buf, w_err)
            });
            let status = child.wait()?;
            (status, stderr_buf, write_err)
        }
        RemuxInput::File(_) => {
            let out = cmd.output()?;
            (out.status, out.stderr, None)
        }
    };
    if status.success() {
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

struct TempFileGuard {
    path: PathBuf,
    committed: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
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
    let mut tmp_guard = TempFileGuard {
        path: tmp_path.clone(),
        committed: false,
    };

    // Reserve generous moov space (~8 KB/s, min 256 KB, max 16 MB) for single-pass faststart.
    // If moov ever exceeds the reservation, fall back seamlessly to two-pass +faststart.
    let track_multiplier = audio_tracks.map(|t| t.len().max(1) as u64).unwrap_or(2);
    let moov_reserve = ((duration_secs.ceil().max(10.0) as u64) * (4_000 + track_multiplier * 1_500))
        .clamp(262_144, 16_777_216);

    let mut output = run_remux_pass(
        ffmpeg_exe,
        &input,
        &tmp_path,
        audio_tracks,
        Some(moov_reserve),
    )?;
    if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Ok(None);
    }
    if !output.status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        output = run_remux_pass(ffmpeg_exe, &input, &tmp_path, audio_tracks, None)?;
    }

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        return Err(RingBufferError::RemuxFailed(stderr));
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
            tmp_guard.committed = true;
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
}
