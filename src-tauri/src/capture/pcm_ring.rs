use super::audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, CHUNK_BYTES, CHUNK_MS};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

/// 64 KB zero block for fast silence fills (matches ~17x 20 ms chunks per write call).
static SILENCE_BLOCK: [u8; 64 * 1024] = [0u8; 64 * 1024];

fn write_silence_bytes(writer: &mut impl Write, mut remaining: u64) -> std::io::Result<()> {
    while remaining > 0 {
        let n = (remaining as usize).min(SILENCE_BLOCK.len());
        writer.write_all(&SILENCE_BLOCK[..n])?;
        remaining -= n as u64;
    }
    Ok(())
}

/// One 20 ms (`CHUNK_BYTES` = 3840 B) non-silent 48 kHz stereo s16 PCM chunk
/// keyed by its exact `chunk_index` tick from the session's shared QPC clock.
#[derive(Debug, Clone)]
pub struct PcmChunk {
    pub chunk_index: u64,
    pub bytes: Arc<[u8]>,
}

/// Immutable slice of a `PcmRingBuffer` aligned to `[start_chunk_index, end_chunk_index)`.
#[derive(Debug, Clone)]
pub struct PcmSnapshot {
    pub start_chunk_index: u64,
    pub end_chunk_index: u64,
    pub chunks: Vec<PcmChunk>,
}

impl PcmSnapshot {
    pub fn is_audible(&self) -> bool {
        !self.chunks.is_empty()
    }

    pub fn total_chunks(&self) -> u64 {
        self.end_chunk_index.saturating_sub(self.start_chunk_index)
    }
}

/// Sparse PCM ring buffer that stores **0 bytes for silence** and keys non-silent
/// 20 ms chunks by exact `chunk_index` so WAV reconstruction has zero sleep-jitter clicks.
pub struct PcmRingBuffer {
    chunks: VecDeque<PcmChunk>,
    max_chunks: u64,
    total_bytes: usize,
    max_bytes: usize,
    latest_chunk_index: u64,
    /// While set, nothing is stored or aged out.
    paused: bool,
}

impl PcmRingBuffer {
    pub fn new(max_duration_secs: f64) -> Self {
        let max_chunks = duration_to_chunks(max_duration_secs);
        // Generous upper bound: full continuous audio for max_duration_secs + 10% headroom
        let max_bytes = ((max_chunks as usize) * CHUNK_BYTES).saturating_add(1024 * 1024);
        Self {
            chunks: VecDeque::new(),
            max_chunks,
            total_bytes: 0,
            max_bytes,
            latest_chunk_index: 0,
            paused: false,
        }
    }

    /// Keeps the stored audio as it is while the video is paused too.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn update_max_duration(&mut self, max_duration_secs: f64) {
        self.max_chunks = duration_to_chunks(max_duration_secs);
        self.max_bytes = ((self.max_chunks as usize) * CHUNK_BYTES).saturating_add(1024 * 1024);
        self.evict_old();
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.total_bytes = 0;
        self.latest_chunk_index = 0;
    }

    pub fn buffered_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn latest_chunk_index(&self) -> u64 {
        self.latest_chunk_index
    }

    /// Records a non-silent 20 ms PCM chunk at exact `chunk_index`.
    pub fn push_chunk(&mut self, chunk_index: u64, bytes: &[u8; CHUNK_BYTES]) {
        if self.paused {
            return;
        }
        if chunk_index > self.latest_chunk_index {
            self.latest_chunk_index = chunk_index;
        }
        // Maintain monotonic order if an out-of-order tick ever occurs
        if let Some(last) = self.chunks.back() {
            if chunk_index <= last.chunk_index {
                self.evict_old();
                return;
            }
        }
        let arc: Arc<[u8]> = Arc::from(&bytes[..]);
        self.total_bytes += arc.len();
        self.chunks.push_back(PcmChunk {
            chunk_index,
            bytes: arc,
        });
        self.evict_old();
    }

    /// Advances the ring clock on a silent tick (storing 0 bytes) while still evicting
    /// chunks that have aged past `max_duration_secs`.
    pub fn advance_clock(&mut self, chunk_index: u64) {
        if !self.paused && chunk_index > self.latest_chunk_index {
            self.latest_chunk_index = chunk_index;
            self.evict_old();
        }
    }

    fn evict_old(&mut self) {
        let min_keep = self.latest_chunk_index.saturating_sub(self.max_chunks);
        while let Some(front) = self.chunks.front() {
            if front.chunk_index < min_keep || self.total_bytes > self.max_bytes {
                if let Some(popped) = self.chunks.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(popped.bytes.len());
                }
            } else {
                break;
            }
        }
    }

    /// Captures a cheap `Arc`-cloned snapshot covering `[start_chunk_index, end_chunk_index)`.
    pub fn snapshot(&self, start_chunk_index: u64, end_chunk_index: u64) -> PcmSnapshot {
        let mut out = Vec::new();
        if end_chunk_index > start_chunk_index {
            let start_pos = self
                .chunks
                .partition_point(|c| c.chunk_index < start_chunk_index);
            for c in self.chunks.iter().skip(start_pos) {
                if c.chunk_index >= end_chunk_index {
                    break;
                }
                out.push(c.clone());
            }
        }
        PcmSnapshot {
            start_chunk_index,
            end_chunk_index,
            chunks: out,
        }
    }
}

/// Converts a video frame index at `fps` into the corresponding 20 ms audio `chunk_index`.
pub fn frame_index_to_chunk_index(frame_index: u64, fps: u32) -> u64 {
    let fps = fps.max(1) as u128;
    let ms = (frame_index as u128) * 1000 / fps;
    (ms / (CHUNK_MS as u128)) as u64
}

fn duration_to_chunks(secs: f64) -> u64 {
    let clamped = secs.max(2.0);
    // Keep 2s extra cushion beyond video duration so alignment to the first kept IDR never clips audio
    ((clamped + 2.0) * 1000.0 / (CHUNK_MS as f64)).ceil() as u64
}

fn write_wav_header(writer: &mut impl Write, data_bytes: u64) -> std::io::Result<()> {
    if data_bytes > u32::MAX as u64 - 36 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "PCM track exceeds 4 GiB RIFF/WAV limit",
        ));
    }
    let data_u32 = data_bytes as u32;
    let riff_size = 36u32 + data_u32;
    let byte_rate: u32 = AUDIO_SAMPLE_RATE * (AUDIO_CHANNELS as u32) * 2;
    let block_align: u16 = AUDIO_CHANNELS * 2;
    let bits_per_sample: u16 = 16;

    writer.write_all(b"RIFF")?;
    writer.write_all(&riff_size.to_le_bytes())?;
    writer.write_all(b"WAVE")?;
    writer.write_all(b"fmt ")?;
    writer.write_all(&16u32.to_le_bytes())?; // PCM fmt chunk size
    writer.write_all(&1u16.to_le_bytes())?; // AudioFormat = PCM
    writer.write_all(&AUDIO_CHANNELS.to_le_bytes())?;
    writer.write_all(&AUDIO_SAMPLE_RATE.to_le_bytes())?;
    writer.write_all(&byte_rate.to_le_bytes())?;
    writer.write_all(&block_align.to_le_bytes())?;
    writer.write_all(&bits_per_sample.to_le_bytes())?;
    writer.write_all(b"data")?;
    writer.write_all(&data_u32.to_le_bytes())?;
    Ok(())
}

/// Writes a sparse `PcmSnapshot` into a contiguous 48 kHz stereo 16-bit WAV file,
/// filling silent gaps with exact zeros so audio stays sample-accurate to video.
pub fn write_pcm_snapshot_to_wav(snapshot: &PcmSnapshot, path: &Path) -> std::io::Result<u64> {
    let total_chunks = snapshot.total_chunks();
    let data_bytes = total_chunks * (CHUNK_BYTES as u64);
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    write_wav_header(&mut writer, data_bytes)?;

    let mut cur = snapshot.start_chunk_index;
    for chunk in &snapshot.chunks {
        if chunk.chunk_index < cur || chunk.chunk_index >= snapshot.end_chunk_index {
            continue;
        }
        if chunk.chunk_index > cur {
            write_silence_bytes(
                &mut writer,
                (chunk.chunk_index - cur) * (CHUNK_BYTES as u64),
            )?;
            cur = chunk.chunk_index;
        }
        writer.write_all(&chunk.bytes)?;
        cur += 1;
    }
    if cur < snapshot.end_chunk_index {
        write_silence_bytes(
            &mut writer,
            (snapshot.end_chunk_index - cur) * (CHUNK_BYTES as u64),
        )?;
    }
    writer.flush()?;
    Ok(44 + data_bytes)
}

/// Appends one sparse framed PCM record (`[chunk_index: u64 LE][3840 B PCM]`) for manual recording.
pub fn append_framed_pcm_chunk(
    writer: &mut impl Write,
    chunk_index: u64,
    bytes: &[u8; CHUNK_BYTES],
) -> std::io::Result<()> {
    writer.write_all(&chunk_index.to_le_bytes())?;
    writer.write_all(bytes)?;
    Ok(())
}

/// Expands a framed manual-recording PCM log into a contiguous WAV aligned to
/// `[start_chunk_index, end_chunk_index)` in a single pass. Returns `Ok(true)` if at least
/// one audible chunk fell inside the range, or `Ok(false)` (leaving no WAV file) if silent.
pub fn framed_pcm_log_to_wav(
    log_path: &Path,
    start_chunk_index: u64,
    end_chunk_index: u64,
    wav_path: &Path,
) -> std::io::Result<bool> {
    if end_chunk_index <= start_chunk_index || !log_path.exists() {
        return Ok(false);
    }

    let record_size = 8 + CHUNK_BYTES;
    let file_len = std::fs::metadata(log_path)?.len();
    if file_len < record_size as u64 {
        return Ok(false);
    }

    let total_chunks = end_chunk_index - start_chunk_index;
    let data_bytes = total_chunks * (CHUNK_BYTES as u64);
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(log_path)?);
    let mut rec = vec![0u8; record_size];
    let mut writer: Option<BufWriter<File>> = None;
    let mut cur = start_chunk_index;

    loop {
        match reader.read_exact(&mut rec) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let idx = u64::from_le_bytes(rec[..8].try_into().unwrap());
        if idx < cur || idx >= end_chunk_index {
            continue;
        }
        let w = match writer {
            Some(ref mut w) => w,
            None => {
                let mut created = BufWriter::with_capacity(256 * 1024, File::create(wav_path)?);
                write_wav_header(&mut created, data_bytes)?;
                writer.insert(created)
            }
        };
        if idx > cur {
            write_silence_bytes(w, (idx - cur) * (CHUNK_BYTES as u64))?;
            cur = idx;
        }
        w.write_all(&rec[8..])?;
        cur += 1;
    }

    let Some(mut w) = writer else {
        return Ok(false);
    };
    if cur < end_chunk_index {
        write_silence_bytes(&mut w, (end_chunk_index - cur) * (CHUNK_BYTES as u64))?;
    }
    w.flush()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tone_chunk(val: i16) -> [u8; CHUNK_BYTES] {
        let mut out = [0u8; CHUNK_BYTES];
        let b = val.to_le_bytes();
        for pair in out.chunks_exact_mut(2) {
            pair[0] = b[0];
            pair[1] = b[1];
        }
        out
    }

    #[test]
    fn test_pcm_ring_skips_silence_and_evicts_old_chunks() {
        let mut ring = PcmRingBuffer::new(2.0); // max_chunks = (2+2)*50 = 200
        let tone = make_tone_chunk(1200);
        ring.push_chunk(10, &tone);
        assert_eq!(ring.buffered_bytes(), CHUNK_BYTES);

        // Advance 250 silent ticks (5s): chunk 10 must be evicted and silence uses 0 bytes
        for idx in 11..=260 {
            ring.advance_clock(idx);
        }
        assert_eq!(ring.buffered_bytes(), 0);

        ring.push_chunk(261, &tone);
        assert_eq!(ring.buffered_bytes(), CHUNK_BYTES);
    }

    #[test]
    fn test_pcm_ring_aligns_slice_to_video_start_ms() {
        // Frame 60 at 60 fps = 1000 ms = chunk 50 (at 20 ms/chunk)
        assert_eq!(frame_index_to_chunk_index(60, 60), 50);
        assert_eq!(frame_index_to_chunk_index(90, 60), 75);

        let mut ring = PcmRingBuffer::new(10.0);
        let tone = make_tone_chunk(2000);
        ring.push_chunk(40, &tone); // before video start
        ring.push_chunk(50, &tone); // at video start
        ring.push_chunk(70, &tone); // inside window
        ring.push_chunk(75, &tone); // at exclusive end

        let snap = ring.snapshot(50, 75);
        assert!(snap.is_audible());
        assert_eq!(snap.total_chunks(), 25);
        assert_eq!(snap.chunks.len(), 2);
        assert_eq!(snap.chunks[0].chunk_index, 50);
        assert_eq!(snap.chunks[1].chunk_index, 70);
    }

    #[test]
    fn test_pcm_ring_writes_contiguous_wav_with_silence_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let wav_path = dir.path().join("sparse.wav");
        let mut ring = PcmRingBuffer::new(10.0);
        let tone = make_tone_chunk(1500);
        ring.push_chunk(12, &tone); // 2 silent chunks before (10, 11), 2 silent chunks after (13, 14)

        let snap = ring.snapshot(10, 15);
        let written = write_pcm_snapshot_to_wav(&snap, &wav_path).unwrap();
        assert_eq!(written, 44 + 5 * CHUNK_BYTES as u64);

        let data = std::fs::read(&wav_path).unwrap();
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        // Chunks 10 & 11 must be silence (all zeros)
        assert!(data[44..44 + 2 * CHUNK_BYTES].iter().all(|&b| b == 0));
        // Chunk 12 must match tone
        assert_eq!(&data[44 + 2 * CHUNK_BYTES..44 + 3 * CHUNK_BYTES], &tone[..]);
        // Chunks 13 & 14 must be silence
        assert!(data[44 + 3 * CHUNK_BYTES..].iter().all(|&b| b == 0));
    }

    #[test]
    fn test_framed_pcm_log_preserves_leading_silence() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("manual.fpcm");
        let wav_path = dir.path().join("manual.wav");
        let tone = make_tone_chunk(3000);

        {
            let mut f = File::create(&log_path).unwrap();
            // Recording starts at chunk 100, user speaks at chunk 103
            append_framed_pcm_chunk(&mut f, 103, &tone).unwrap();
        }

        let audible = framed_pcm_log_to_wav(&log_path, 100, 105, &wav_path).unwrap();
        assert!(audible);
        let data = std::fs::read(&wav_path).unwrap();
        assert_eq!(data.len(), 44 + 5 * CHUNK_BYTES);
        assert!(data[44..44 + 3 * CHUNK_BYTES].iter().all(|&b| b == 0));
        assert_eq!(&data[44 + 3 * CHUNK_BYTES..44 + 4 * CHUNK_BYTES], &tone[..]);
        assert!(data[44 + 4 * CHUNK_BYTES..].iter().all(|&b| b == 0));
    }

    #[test]
    fn test_pcm_ring_clear_resets_clock_for_new_session() {
        let mut ring = PcmRingBuffer::new(2.0);
        let tone = make_tone_chunk(1800);
        // Simulate a previous session that ran for 5 minutes (chunk 15_000)
        ring.push_chunk(15_000, &tone);
        assert_eq!(ring.buffered_bytes(), CHUNK_BYTES);

        // Restart capture session: clear() must reset latest_chunk_index so chunk 0 isn't evicted
        ring.clear();
        assert_eq!(ring.latest_chunk_index(), 0);
        ring.push_chunk(0, &tone);
        assert_eq!(ring.buffered_bytes(), CHUNK_BYTES);
        let snap = ring.snapshot(0, 5);
        assert!(snap.is_audible());
        assert_eq!(snap.chunks.len(), 1);
        assert_eq!(snap.chunks[0].chunk_index, 0);
    }
}
