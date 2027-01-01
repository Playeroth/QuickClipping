use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("Invalid timeline: {0}")]
    InvalidTimeline(String),
    #[error("Invalid target size: {0}")]
    InvalidTargetSize(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("FFmpeg export failed: {0}")]
    FfmpegFailed(String),
    #[error("Export cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TimeRange {
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditTimeline {
    pub total_duration: f64,
    pub trim_start: f64,
    pub trim_end: f64,
    pub cuts: Vec<TimeRange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackMix {
    pub track_index: usize,
    pub label: String,
    pub muted: bool,
    pub volume: f32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CutoutRect {
    /// Normalized 0..1 coordinates relative to source video frame
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutoutFilterPlan {
    /// Optional crop `(w, h, x, y)` in even source pixels when cutouts cover full edges.
    pub crop: Option<(u32, u32, u32, u32)>,
    /// Interior black-fill boxes `(x, y, w, h)` relative to the post-crop frame.
    pub drawboxes: Vec<(u32, u32, u32, u32)>,
    /// Black-fill strips `(x, y, w, h)` in uncropped source pixels matching cropped-off edges,
    /// applied before zoom `split` so zoomed insets cannot leak redacted edge pixels.
    pub edge_redaction_boxes: Vec<(u32, u32, u32, u32)>,
}

/// Computes up to 4 non-empty black-fill strips in uncropped source pixels covering everything
/// outside `crop = (cw, ch, cx, cy)`.
pub fn compute_edge_crop_redaction_boxes(
    src_w: u32,
    src_h: u32,
    crop: (u32, u32, u32, u32),
) -> Vec<(u32, u32, u32, u32)> {
    let (cw, ch, cx, cy) = crop;
    let cx_clamped = cx.min(src_w);
    let cy_clamped = cy.min(src_h);
    let right_x = cx_clamped.saturating_add(cw).min(src_w);
    let bottom_y = cy_clamped.saturating_add(ch).min(src_h);
    let mut boxes = Vec::new();
    if cx_clamped > 0 {
        boxes.push((0, 0, cx_clamped, src_h));
    }
    if right_x < src_w {
        boxes.push((right_x, 0, src_w.saturating_sub(right_x), src_h));
    }
    if cy_clamped > 0 {
        boxes.push((0, 0, src_w, cy_clamped));
    }
    if bottom_y < src_h {
        boxes.push((0, bottom_y, src_w, src_h.saturating_sub(bottom_y)));
    }
    boxes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoPassMode<'a> {
    None,
    Pass1 { log_prefix: &'a Path },
    Pass2 { log_prefix: &'a Path },
}

/// Resolves normalized cutout rectangles into an optional full-side auto-crop plus interior black boxes.
/// Any cutout spanning a full side edge (>=94% of height on left/right, or >=94% of width on top/bottom)
/// automatically crops/resizes the output video instead of leaving black bars.
pub fn resolve_cutout_plan(src_w: u32, src_h: u32, cutouts: &[CutoutRect]) -> CutoutFilterPlan {
    if cutouts.is_empty() || src_w < 64 || src_h < 64 {
        return CutoutFilterPlan {
            crop: None,
            drawboxes: Vec::new(),
            edge_redaction_boxes: Vec::new(),
        };
    }

    const EDGE_EPS: f64 = 0.03;
    let mut crop_l = 0.0f64;
    let mut crop_r = 1.0f64;
    let mut crop_t = 0.0f64;
    let mut crop_b = 1.0f64;
    let mut edge_cutouts: Vec<(f64, f64, f64, f64)> = Vec::new();
    let mut interior: Vec<(f64, f64, f64, f64)> = Vec::new();

    for c in cutouts {
        if !c.x.is_finite() || !c.y.is_finite() || !c.w.is_finite() || !c.h.is_finite() {
            continue;
        }
        let x0 = c.x.clamp(0.0, 1.0);
        let y0 = c.y.clamp(0.0, 1.0);
        let x1 = (c.x + c.w).clamp(0.0, 1.0);
        let y1 = (c.y + c.h).clamp(0.0, 1.0);
        if x1 - x0 < 0.005 || y1 - y0 < 0.005 {
            continue;
        }
        let full_h = y0 <= EDGE_EPS && y1 >= 1.0 - EDGE_EPS;
        let full_w = x0 <= EDGE_EPS && x1 >= 1.0 - EDGE_EPS;

        if full_h && x0 <= EDGE_EPS && x1 < 0.95 {
            crop_l = crop_l.max(x1);
            edge_cutouts.push((x0, y0, x1, y1));
        } else if full_h && x1 >= 1.0 - EDGE_EPS && x0 > 0.05 {
            crop_r = crop_r.min(x0);
            edge_cutouts.push((x0, y0, x1, y1));
        } else if full_w && y0 <= EDGE_EPS && y1 < 0.95 {
            crop_t = crop_t.max(y1);
            edge_cutouts.push((x0, y0, x1, y1));
        } else if full_w && y1 >= 1.0 - EDGE_EPS && y0 > 0.05 {
            crop_b = crop_b.min(y0);
            edge_cutouts.push((x0, y0, x1, y1));
        } else {
            interior.push((x0, y0, x1, y1));
        }
    }

    let mut cx = ((crop_l * src_w as f64).round() as u32) & !1;
    let mut cy = ((crop_t * src_h as f64).round() as u32) & !1;
    let right_px = ((crop_r * src_w as f64).round() as u32).min(src_w) & !1;
    let bottom_px = ((crop_b * src_h as f64).round() as u32).min(src_h) & !1;

    let (crop, out_w, out_h) = if right_px > cx + 64 && bottom_px > cy + 64 {
        let cw = (right_px - cx) & !1;
        let ch = (bottom_px - cy) & !1;
        if cx > 0 || cy > 0 || cw < src_w || ch < src_h {
            (Some((cw, ch, cx, cy)), cw, ch)
        } else {
            cx = 0;
            cy = 0;
            (None, src_w, src_h)
        }
    } else {
        // Opposing edge cutouts left <64px: preserve them as solid black drawboxes instead of dropping them.
        interior.extend(edge_cutouts);
        cx = 0;
        cy = 0;
        (None, src_w, src_h)
    };

    let mut drawboxes = Vec::new();
    for (x0, y0, x1, y1) in interior {
        let px0 = (x0 * src_w as f64).round() as i64 - cx as i64;
        let py0 = (y0 * src_h as f64).round() as i64 - cy as i64;
        let px1 = (x1 * src_w as f64).round() as i64 - cx as i64;
        let py1 = (y1 * src_h as f64).round() as i64 - cy as i64;
        let bx0 = px0.clamp(0, out_w as i64) as u32;
        let by0 = py0.clamp(0, out_h as i64) as u32;
        let bx1 = px1.clamp(0, out_w as i64) as u32;
        let by1 = py1.clamp(0, out_h as i64) as u32;
        if bx1 > bx0 + 1 && by1 > by0 + 1 {
            drawboxes.push((bx0, by0, bx1 - bx0, by1 - by0));
        }
    }

    let edge_redaction_boxes = crop
        .map(|c| compute_edge_crop_redaction_boxes(src_w, src_h, c))
        .unwrap_or_default();

    CutoutFilterPlan {
        crop,
        drawboxes,
        edge_redaction_boxes,
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ZoomOverlay {
    /// Normalized 0..1 source region copied from the main video frame
    pub src: CutoutRect,
    /// Normalized 0..1 destination box where the magnified copy is drawn
    pub dst: CutoutRect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoomOverlayPx {
    pub sx: u32,
    pub sy: u32,
    pub sw: u32,
    pub sh: u32,
    pub dx: u32,
    pub dy: u32,
    pub dw: u32,
    pub dh: u32,
}

fn rect_to_even_px(r: &CutoutRect, max_w: u32, max_h: u32) -> Option<(u32, u32, u32, u32)> {
    if !r.x.is_finite() || !r.y.is_finite() || !r.w.is_finite() || !r.h.is_finite() {
        return None;
    }
    let x0 = r.x.clamp(0.0, 1.0);
    let y0 = r.y.clamp(0.0, 1.0);
    let x1 = (r.x + r.w).clamp(0.0, 1.0);
    let y1 = (r.y + r.h).clamp(0.0, 1.0);
    let px0 = (((x0 * max_w as f64).round() as u32).min(max_w)) & !1;
    let py0 = (((y0 * max_h as f64).round() as u32).min(max_h)) & !1;
    let px1 = (((x1 * max_w as f64).round() as u32).min(max_w)) & !1;
    let py1 = (((y1 * max_h as f64).round() as u32).min(max_h)) & !1;
    if px1 <= px0 + 3 || py1 <= py0 + 3 {
        return None;
    }
    Some((px0, py0, (px1 - px0) & !1, (py1 - py0) & !1))
}

/// Resolves normalized floating zoom overlays into clamped even source/destination pixel rects.
pub fn resolve_zoom_overlays(
    src_w: u32,
    src_h: u32,
    overlays: &[ZoomOverlay],
) -> Vec<ZoomOverlayPx> {
    if overlays.is_empty() || src_w < 16 || src_h < 16 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(overlays.len());
    for z in overlays {
        let Some((sx, sy, sw, sh)) = rect_to_even_px(&z.src, src_w, src_h) else {
            continue;
        };
        let Some((dx, dy, dw, dh)) = rect_to_even_px(&z.dst, src_w, src_h) else {
            continue;
        };
        out.push(ZoomOverlayPx {
            sx,
            sy,
            sw,
            sh,
            dx,
            dy,
            dw,
            dh,
        });
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub input_path: String,
    pub output_path: String,
    pub timeline: EditTimeline,
    pub audio_tracks: Vec<AudioTrackMix>,
    /// Desired max file size in decimal MB (1 MB = 1,000,000 bytes). None = original quality.
    pub target_mb: Option<f64>,
    pub allow_auto_downscale: bool,
    pub use_cpu_two_pass: bool,
    pub source_width: u32,
    pub source_height: u32,
    pub source_fps: f64,
    #[serde(default)]
    pub cutouts: Vec<CutoutRect>,
    #[serde(default)]
    pub zoom_overlays: Vec<ZoomOverlay>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompressionPlan {
    pub kept_duration_secs: f64,
    pub target_bytes: Option<u64>,
    pub video_kbps: Option<u32>,
    pub audio_kbps: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub output_fps: f64,
    pub bpp: Option<f64>,
    pub all_audio_muted: bool,
    pub stream_copy: bool,
    #[serde(default)]
    pub needs_scale: bool,
    #[serde(default)]
    pub needs_fps_filter: bool,
    /// Keep the video stream bit-for-bit and only re-encode the audio mix.
    #[serde(default)]
    pub video_copy: bool,
    /// Bitrate ceiling for quality-based exports, raised to match high-bitrate sources.
    #[serde(default = "default_max_video_kbps")]
    pub max_video_kbps: u32,
}

const DEFAULT_MAX_VIDEO_KBPS: u32 = 9_500;

fn default_max_video_kbps() -> u32 {
    DEFAULT_MAX_VIDEO_KBPS
}

/// Average bitrate of the source file, or `None` when it cannot be determined.
fn source_kbps(source_bytes: u64, duration_secs: f64) -> Option<u32> {
    (source_bytes > 0 && duration_secs > 0.0)
        .then(|| (source_bytes as f64 * 8.0 / duration_secs / 1000.0).ceil() as u32)
}

fn is_uncut_full(kept_segments: &[TimeRange], timeline: &EditTimeline) -> bool {
    kept_segments.len() == 1
        && kept_segments[0].start <= 0.02
        && (timeline.total_duration - kept_segments[0].end).abs() <= 0.02
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub output_path: String,
    pub bytes_written: u64,
    pub kept_duration_secs: f64,
    pub retried_for_size: bool,
    pub plan: CompressionPlan,
    /// Set when the export succeeded but copying it to the clipboard did not.
    #[serde(default)]
    pub copy_error: Option<String>,
}

const MIN_SEGMENT_SECS: f64 = 0.05;
const CONTAINER_SAFETY_FACTOR: f64 = 0.94;
const MIN_COMFORTABLE_BPP: f64 = 0.045;

/// Resolves non-overlapping kept segments inside `[trim_start, trim_end]` minus any `cuts`.
pub fn resolve_kept_segments(timeline: &EditTimeline) -> Result<Vec<TimeRange>, ExportError> {
    if !timeline.total_duration.is_finite() || timeline.total_duration <= 0.0 {
        return Err(ExportError::InvalidTimeline(
            "total_duration must be positive".into(),
        ));
    }

    if !timeline.trim_start.is_finite() || !timeline.trim_end.is_finite() {
        return Err(ExportError::InvalidTimeline(
            "trim bounds must be finite".into(),
        ));
    }
    let start = timeline.trim_start.clamp(0.0, timeline.total_duration);
    let end = timeline.trim_end.clamp(0.0, timeline.total_duration);
    if end - start < MIN_SEGMENT_SECS {
        return Err(ExportError::InvalidTimeline(
            "trim range is empty or too short".into(),
        ));
    }

    let mut cuts: Vec<TimeRange> = timeline
        .cuts
        .iter()
        .filter_map(|c| {
            let cs = c.start.clamp(start, end);
            let ce = c.end.clamp(start, end);
            if ce > cs {
                Some(TimeRange { start: cs, end: ce })
            } else {
                None
            }
        })
        .collect();

    cuts.sort_by(|a, b| a.start.total_cmp(&b.start));

    // Merge overlapping or touching cuts
    let mut merged: Vec<TimeRange> = Vec::new();
    for cut in cuts {
        if let Some(last) = merged.last_mut() {
            if cut.start <= last.end + 1e-4 {
                last.end = last.end.max(cut.end);
                continue;
            }
        }
        merged.push(cut);
    }

    let mut kept = Vec::new();
    let mut cursor = start;
    for cut in merged {
        if cut.start - cursor >= MIN_SEGMENT_SECS {
            kept.push(TimeRange {
                start: cursor,
                end: cut.start,
            });
        }
        cursor = cursor.max(cut.end);
    }
    if end - cursor >= MIN_SEGMENT_SECS {
        kept.push(TimeRange {
            start: cursor,
            end,
        });
    }

    if kept.is_empty() {
        return Err(ExportError::InvalidTimeline(
            "all content was cut out".into(),
        ));
    }

    Ok(kept)
}

/// Computes an exact target-MB compression plan with adaptive audio bitrate and BPP resolution ladder.
pub fn compute_compression_plan(
    kept_segments: &[TimeRange],
    audio_tracks: &[AudioTrackMix],
    target_mb: Option<f64>,
    allow_auto_downscale: bool,
    source_width: u32,
    source_height: u32,
    source_fps: f64,
    timeline: &EditTimeline,
) -> Result<CompressionPlan, ExportError> {
    let kept_duration_secs: f64 = kept_segments.iter().map(|s| s.end - s.start).sum();
    if kept_duration_secs < MIN_SEGMENT_SECS {
        return Err(ExportError::InvalidTimeline(
            "kept duration is too short".into(),
        ));
    }

    let src_w = (source_width.max(320)) & !1;
    let src_h = (source_height.max(240)) & !1;
    let src_fps = source_fps.clamp(15.0, 120.0);

    let enabled_tracks: Vec<&AudioTrackMix> = audio_tracks
        .iter()
        .filter(|t| !t.muted && t.volume > 0.001)
        .collect();
    let all_audio_muted = enabled_tracks.is_empty();

    let is_uncut_full = is_uncut_full(kept_segments, timeline);
    let audio_is_untouched = audio_tracks.len() <= 1
        && enabled_tracks.len() == audio_tracks.len()
        && enabled_tracks.iter().all(|t| (t.volume - 1.0).abs() < 0.01);

    let Some(mb) = target_mb else {
        return Ok(CompressionPlan {
            kept_duration_secs,
            target_bytes: None,
            video_kbps: None,
            audio_kbps: if all_audio_muted { 0 } else { 160 },
            output_width: src_w,
            output_height: src_h,
            output_fps: src_fps,
            bpp: None,
            all_audio_muted,
            stream_copy: is_uncut_full && audio_is_untouched,
            needs_scale: false,
            needs_fps_filter: false,
            video_copy: is_uncut_full && !audio_is_untouched,
            max_video_kbps: DEFAULT_MAX_VIDEO_KBPS,
        });
    };

    if !mb.is_finite() || mb < 0.5 || mb > 4096.0 {
        return Err(ExportError::InvalidTargetSize(
            "target_mb must be between 0.5 and 4096 MB".into(),
        ));
    }

    // Decimal MB (1 MB = 1,000,000 bytes) — strictly safer than binary MiB upload limits.
    let target_bytes = (mb * 1_000_000.0).round() as u64;
    let total_budget_bps = (target_bytes as f64 * 8.0 * CONTAINER_SAFETY_FACTOR) / kept_duration_secs;

    let audio_kbps: u32 = if all_audio_muted {
        0
    } else if total_budget_bps < 700_000.0 {
        64
    } else if total_budget_bps < 1_200_000.0 {
        96
    } else {
        128
    };

    let video_kbps = ((total_budget_bps / 1000.0) - audio_kbps as f64)
        .max(150.0)
        .min(50_000.0)
        .floor() as u32;

    // Smart BPP quality ladder (never upscales above source)
    let mut out_w = src_w;
    let mut out_h = src_h;
    let mut out_fps = src_fps;

    let calc_bpp = |w: u32, h: u32, fps: f64| -> f64 {
        (video_kbps as f64 * 1000.0) / (w as f64 * h as f64 * fps)
    };

    if allow_auto_downscale {
        let scale_for_height = |target_h: u32| -> (u32, u32) {
            let h = src_h.min(target_h) & !1;
            let w = (((src_w as f64) * (h as f64) / (src_h.max(1) as f64)).round() as u32).max(2) & !1;
            (w.max(2), h.max(2))
        };
        let (w720, h720) = scale_for_height(720);
        let (w480, h480) = scale_for_height(480);
        let ladder: [(u32, u32, f64); 6] = [
            (src_w, src_h, src_fps),
            (src_w, src_h, src_fps.min(60.0)),
            (src_w, src_h, src_fps.min(30.0)),
            (w720, h720, src_fps.min(60.0)),
            (w720, h720, src_fps.min(30.0)),
            (w480, h480, src_fps.min(30.0)),
        ];
        for (cw, ch, cfps) in ladder {
            let ew = cw & !1;
            let eh = ch & !1;
            out_w = ew;
            out_h = eh;
            out_fps = cfps;
            if calc_bpp(ew, eh, cfps) >= MIN_COMFORTABLE_BPP {
                break;
            }
        }
    }

    let final_bpp = calc_bpp(out_w, out_h, out_fps);

    Ok(CompressionPlan {
        kept_duration_secs,
        target_bytes: Some(target_bytes),
        video_kbps: Some(video_kbps),
        audio_kbps,
        output_width: out_w,
        output_height: out_h,
        output_fps: out_fps,
        bpp: Some(final_bpp),
        all_audio_muted,
        stream_copy: false,
        needs_scale: out_w != src_w || out_h != src_h,
        needs_fps_filter: (out_fps - src_fps).abs() > 0.5,
        video_copy: false,
        max_video_kbps: DEFAULT_MAX_VIDEO_KBPS,
    })
}

/// Computes a tightened video bitrate when a VBR pass overshoots `target_bytes`.
pub fn compute_overshoot_retry_kbps(
    prev_video_kbps: u32,
    actual_bytes: u64,
    target_bytes: u64,
) -> u32 {
    if actual_bytes == 0 || target_bytes == 0 {
        return prev_video_kbps.max(100);
    }
    let scale = (target_bytes as f64 * 0.95) / actual_bytes as f64;
    let scaled = (prev_video_kbps as f64 * scale).floor() as u32;
    scaled.clamp(100, prev_video_kbps.saturating_sub(40).max(100))
}

/// Builds complete FFmpeg CLI arguments for lossless copy, multi-cut NVENC, or Target-MB export.
#[allow(clippy::too_many_arguments)]
pub fn build_ffmpeg_export_args(
    input_path: &Path,
    output_path: &Path,
    kept_segments: &[TimeRange],
    audio_tracks: &[AudioTrackMix],
    plan: &CompressionPlan,
    use_cpu_encoder: bool,
    override_video_kbps: Option<u32>,
    cutout_plan: Option<&CutoutFilterPlan>,
    zoom_overlays: &[ZoomOverlayPx],
) -> Vec<String> {
    build_ffmpeg_export_args_with_pass(
        input_path,
        output_path,
        kept_segments,
        audio_tracks,
        plan,
        use_cpu_encoder,
        override_video_kbps,
        cutout_plan,
        zoom_overlays,
        TwoPassMode::None,
    )
}

/// Like `build_ffmpeg_export_args`, with optional real 2-pass `libx264` control for Target-MB mode.
#[allow(clippy::too_many_arguments)]
pub fn build_ffmpeg_export_args_with_pass(
    input_path: &Path,
    output_path: &Path,
    kept_segments: &[TimeRange],
    audio_tracks: &[AudioTrackMix],
    plan: &CompressionPlan,
    use_cpu_encoder: bool,
    override_video_kbps: Option<u32>,
    cutout_plan: Option<&CutoutFilterPlan>,
    zoom_overlays: &[ZoomOverlayPx],
    pass_mode: TwoPassMode<'_>,
) -> Vec<String> {
    let is_pass1 =
        use_cpu_encoder && override_video_kbps.or(plan.video_kbps).is_some() && matches!(pass_mode, TwoPassMode::Pass1 { .. });
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-progress".to_string(),
        "pipe:1".to_string(),
    ];

    let has_cutouts = cutout_plan
        .map(|cp| cp.crop.is_some() || !cp.drawboxes.is_empty())
        .unwrap_or(false);
    let has_zoom = !zoom_overlays.is_empty();

    let is_mkv = output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mkv"));

    if plan.stream_copy && !has_cutouts && !has_zoom {
        args.extend([
            "-i".into(),
            input_path.to_string_lossy().to_string(),
            "-map".into(),
            "0".into(),
            "-c".into(),
            "copy".into(),
        ]);
        if !is_mkv {
            args.extend(["-movflags".into(), "+faststart".into()]);
        } else {
            args.extend(["-f".into(), "matroska".into()]);
        }
        args.push(output_path.to_string_lossy().to_string());
        return args;
    }

    let enabled_tracks: Vec<&AudioTrackMix> = audio_tracks
        .iter()
        .filter(|t| !t.muted && t.volume > 0.001)
        .collect();

    if plan.video_copy && !has_cutouts && !has_zoom {
        args.extend(["-i".into(), input_path.to_string_lossy().to_string()]);
        if enabled_tracks.is_empty() {
            args.extend(["-map".into(), "0:v:0".into(), "-an".into()]);
        } else {
            let mut parts: Vec<String> = enabled_tracks
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let vol = t.volume.clamp(0.0, 2.0);
                    format!("[0:a:{}]volume={vol:.3}[at{i}]", t.track_index)
                })
                .collect();
            let inputs: String = (0..enabled_tracks.len()).map(|i| format!("[at{i}]")).collect();
            parts.push(format!(
                "{inputs}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95[aout]",
                enabled_tracks.len()
            ));
            args.extend([
                "-filter_complex".into(),
                parts.join(";"),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "[aout]".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                format!("{}k", plan.audio_kbps),
                "-ac".into(),
                "2".into(),
                "-ar".into(),
                "48000".into(),
            ]);
        }
        args.extend(["-c:v".into(), "copy".into()]);
        if is_mkv {
            args.extend(["-f".into(), "matroska".into()]);
        } else {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
        args.push(output_path.to_string_lossy().to_string());
        return args;
    }

    let mut filter_parts: Vec<String> = Vec::new();
    let mut v_labels: Vec<String> = Vec::new();

    // Seek directly to each kept segment (up to 16 segments) so FFmpeg never decodes
    // deleted middle sections or pays GPU->CPU->GPU hwaccel roundtrip overhead.
    let use_per_segment_seek = !kept_segments.is_empty() && kept_segments.len() <= 16;

    if use_per_segment_seek {
        for (i, seg) in kept_segments.iter().enumerate() {
            let dur = (seg.end - seg.start).max(0.01);
            args.extend([
                "-ss".into(),
                format!("{:.6}", seg.start.max(0.0)),
                "-t".into(),
                format!("{dur:.6}"),
                "-i".into(),
                input_path.to_string_lossy().to_string(),
            ]);
            filter_parts.push(format!("[{i}:v]setpts=PTS-STARTPTS[v{i}]"));
            v_labels.push(format!("[v{i}]"));
        }
    } else {
        let first_start = kept_segments.first().map(|s| s.start).unwrap_or(0.0);
        let last_end = kept_segments.last().map(|s| s.end).unwrap_or(0.0);
        let seek_offset = if first_start > 0.25 { first_start } else { 0.0 };
        if seek_offset > 0.0 {
            args.extend(["-ss".into(), format!("{seek_offset:.6}")]);
        }
        if last_end > seek_offset {
            let span = (last_end - seek_offset) + 0.2;
            args.extend(["-t".into(), format!("{span:.6}")]);
        }
        args.extend(["-i".into(), input_path.to_string_lossy().to_string()]);
        for (i, seg) in kept_segments.iter().enumerate() {
            let rel_start = (seg.start - seek_offset).max(0.0);
            let rel_end = (seg.end - seek_offset).max(rel_start + 0.01);
            filter_parts.push(format!(
                "[0:v]trim=start={rel_start:.6}:end={rel_end:.6},setpts=PTS-STARTPTS[v{i}]"
            ));
            v_labels.push(format!("[v{i}]"));
        }
    }

    let mut v_post_filters: Vec<String> = Vec::new();
    let mut v_pre_zoom_filters: Vec<String> = Vec::new();
    if let Some(cp) = cutout_plan {
        if let Some((cw, ch, cx, cy)) = cp.crop {
            v_post_filters.push(format!("crop={cw}:{ch}:{cx}:{cy}"));
        }
        // Apply interior blackout drawboxes before zoom splits so zoomed overlays cannot leak redacted pixels.
        let target_drawbox_vec = if has_zoom {
            &mut v_pre_zoom_filters
        } else {
            &mut v_post_filters
        };
        if has_zoom {
            let (ox, oy) = cutout_plan
                .and_then(|p| p.crop)
                .map(|(_, _, cx, cy)| (cx, cy))
                .unwrap_or((0, 0));
            for &(bx, by, bw, bh) in &cp.drawboxes {
                target_drawbox_vec.push(format!(
                    "drawbox=x={}:y={}:w={bw}:h={bh}:color=black:t=fill",
                    bx.saturating_add(ox),
                    by.saturating_add(oy)
                ));
            }
            for &(bx, by, bw, bh) in &cp.edge_redaction_boxes {
                target_drawbox_vec.push(format!(
                    "drawbox=x={bx}:y={by}:w={bw}:h={bh}:color=black:t=fill"
                ));
            }
        } else {
            for &(bx, by, bw, bh) in &cp.drawboxes {
                target_drawbox_vec.push(format!("drawbox=x={bx}:y={by}:w={bw}:h={bh}:color=black:t=fill"));
            }
        }
    }
    if plan.needs_scale {
        v_post_filters.push(format!(
            "scale={}:{}:flags=lanczos",
            plan.output_width, plan.output_height
        ));
    }
    if plan.needs_fps_filter {
        v_post_filters.push(format!("fps={:.3}", plan.output_fps));
    }
    let post_chain = v_post_filters.join(",");
    let has_post = !post_chain.is_empty();

    if kept_segments.len() == 1 {
        if !has_zoom && !has_post {
            if let Some(last) = filter_parts.last_mut() {
                *last = last.replace("[v0]", "[vout]");
            }
        } else if !has_zoom {
            filter_parts.push(format!("[v0]{post_chain}[vout]"));
        } else {
            if let Some(last) = filter_parts.last_mut() {
                *last = last.replace("[v0]", "[vbase]");
            }
        }
    } else if !has_zoom && !has_post {
        filter_parts.push(format!(
            "{}concat=n={}:v=1:a=0[vout]",
            v_labels.join(""),
            kept_segments.len()
        ));
    } else if !has_zoom {
        filter_parts.push(format!(
            "{}concat=n={}:v=1:a=0,{post_chain}[vout]",
            v_labels.join(""),
            kept_segments.len()
        ));
    } else {
        filter_parts.push(format!(
            "{}concat=n={}:v=1:a=0[vbase]",
            v_labels.join(""),
            kept_segments.len()
        ));
    }

    if has_zoom {
        let base_in = if v_pre_zoom_filters.is_empty() {
            "[vbase]".to_string()
        } else {
            filter_parts.push(format!("[vbase]{}[vredacted]", v_pre_zoom_filters.join(",")));
            "[vredacted]".to_string()
        };
        let mut split_labels = vec!["[zb0]".to_string()];
        for i in 0..zoom_overlays.len() {
            split_labels.push(format!("[zs{i}]"));
        }
        filter_parts.push(format!(
            "{base_in}split={}{}",
            zoom_overlays.len() + 1,
            split_labels.join("")
        ));
        for (i, z) in zoom_overlays.iter().enumerate() {
            filter_parts.push(format!(
                "[zs{i}]crop={}:{}:{}:{},scale={}:{}:flags=lanczos[z{i}]",
                z.sw, z.sh, z.sx, z.sy, z.dw, z.dh
            ));
            let next_label = if i + 1 == zoom_overlays.len() && !has_post {
                "[vout]".to_string()
            } else {
                format!("[zb{}]", i + 1)
            };
            filter_parts.push(format!(
                "[zb{i}][z{i}]overlay=x={}:y={}{next_label}",
                z.dx, z.dy
            ));
        }
        if has_post {
            filter_parts.push(format!(
                "[zb{}]{post_chain}[vout]",
                zoom_overlays.len()
            ));
        }
    }

    // Audio filter graph: trim+asetpts each enabled track per segment, concat per track, then amix(normalize=0).
    // Skip completely on x264 Pass 1 so FFmpeg does not reject an unmapped `[aout]` filter output.
    if !is_pass1 && !enabled_tracks.is_empty() {
        let first_start = kept_segments.first().map(|s| s.start).unwrap_or(0.0);
        let seek_offset = if !use_per_segment_seek && first_start > 0.25 {
            first_start
        } else {
            0.0
        };
        let mut mixed_inputs: Vec<String> = Vec::new();
        for (ti, track) in enabled_tracks.iter().enumerate() {
            let mut seg_labels = Vec::new();
            for (si, seg) in kept_segments.iter().enumerate() {
                if use_per_segment_seek {
                    filter_parts.push(format!(
                        "[{si}:a:{}]asetpts=PTS-STARTPTS[a{ti}_{si}]",
                        track.track_index
                    ));
                } else {
                    let rel_start = (seg.start - seek_offset).max(0.0);
                    let rel_end = (seg.end - seek_offset).max(rel_start + 0.01);
                    filter_parts.push(format!(
                        "[0:a:{}]atrim=start={rel_start:.6}:end={rel_end:.6},asetpts=PTS-STARTPTS[a{ti}_{si}]",
                        track.track_index
                    ));
                }
                seg_labels.push(format!("[a{ti}_{si}]"));
            }
            let vol = track.volume.clamp(0.0, 2.0);
            if kept_segments.len() == 1 {
                filter_parts.push(format!("[a{ti}_0]volume={vol:.3}[at{ti}]"));
            } else {
                filter_parts.push(format!(
                    "{}concat=n={}:v=0:a=1,volume={vol:.3}[at{ti}]",
                    seg_labels.join(""),
                    kept_segments.len()
                ));
            }
            mixed_inputs.push(format!("[at{ti}]"));
        }

        if mixed_inputs.len() == 1 {
            filter_parts.push("[at0]alimiter=limit=0.95[aout]".to_string());
        } else {
            filter_parts.push(format!(
                "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95[aout]",
                mixed_inputs.join(""),
                mixed_inputs.len()
            ));
        }
    }

    args.push("-filter_complex".into());
    args.push(filter_parts.join(";"));
    args.extend(["-map".into(), "[vout]".into()]);

    if is_pass1 || enabled_tracks.is_empty() {
        args.push("-an".into());
    } else {
        args.extend([
            "-map".into(),
            "[aout]".into(),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{}k", plan.audio_kbps),
            "-ac".into(),
            "2".into(),
            "-ar".into(),
            "48000".into(),
        ]);
    }

    let video_kbps = override_video_kbps.or(plan.video_kbps);
    if use_cpu_encoder {
        args.extend(["-c:v".into(), "libx264".into(), "-preset".into(), "medium".into()]);
        if let Some(vk) = video_kbps {
            let maxrate = ((vk as f64) * 1.05).round() as u32;
            let bufsize = ((vk as f64) * 1.5).round() as u32;
            args.extend([
                "-b:v".into(),
                format!("{vk}k"),
                "-maxrate".into(),
                format!("{maxrate}k"),
                "-bufsize".into(),
                format!("{bufsize}k"),
            ]);
            match pass_mode {
                TwoPassMode::Pass1 { log_prefix } => {
                    args.extend([
                        "-pass".into(),
                        "1".into(),
                        "-passlogfile".into(),
                        log_prefix.to_string_lossy().to_string(),
                    ]);
                }
                TwoPassMode::Pass2 { log_prefix } => {
                    args.extend([
                        "-pass".into(),
                        "2".into(),
                        "-passlogfile".into(),
                        log_prefix.to_string_lossy().to_string(),
                    ]);
                }
                TwoPassMode::None => {}
            }
        } else {
            args.extend([
                "-crf".into(),
                "23".into(),
                "-maxrate".into(),
                format!("{}k", plan.max_video_kbps),
                "-bufsize".into(),
                format!("{}k", plan.max_video_kbps * 2),
            ]);
        }
    } else if let Some(vk) = video_kbps {
        let maxrate = ((vk as f64) * 1.05).round() as u32;
        let bufsize = ((vk as f64) * 1.5).round() as u32;
        args.extend([
            "-c:v".into(),
            "h264_nvenc".into(),
            "-preset".into(),
            "p3".into(),
            "-spatial-aq".into(),
            "1".into(),
            "-rc".into(),
            "vbr".into(),
            "-multipass".into(),
            "qres".into(),
            "-b:v".into(),
            format!("{vk}k"),
            "-maxrate".into(),
            format!("{maxrate}k"),
            "-bufsize".into(),
            format!("{bufsize}k"),
        ]);
    } else {
        args.extend([
            "-c:v".into(),
            "h264_nvenc".into(),
            "-preset".into(),
            "p4".into(),
            "-spatial-aq".into(),
            "1".into(),
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            "25".into(),
            "-b:v".into(),
            "0".into(),
            "-maxrate".into(),
            format!("{}k", plan.max_video_kbps),
            "-bufsize".into(),
            format!("{}k", plan.max_video_kbps * 2),
        ]);
    }

    args.extend([
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-color_range".into(),
        "tv".into(),
        "-colorspace".into(),
        "bt709".into(),
        "-color_primaries".into(),
        "bt709".into(),
        "-color_trc".into(),
        "bt709".into(),
    ]);
    if is_pass1 {
        args.extend(["-f".into(), "null".into()]);
        #[cfg(windows)]
        args.push("NUL".into());
        #[cfg(not(windows))]
        args.push("/dev/null".into());
    } else if is_mkv {
        args.extend(["-f".into(), "matroska".into()]);
        args.push(output_path.to_string_lossy().to_string());
    } else {
        args.extend(["-movflags".into(), "+faststart".into()]);
        args.push(output_path.to_string_lossy().to_string());
    }

    args
}

/// Runs FFmpeg export with progress callback (`0.0..=1.0`) and automatic Target-MB overshoot retry guard.
pub fn execute_export<F>(
    ffmpeg_exe: &Path,
    req: &ExportRequest,
    on_progress: F,
) -> Result<ExportResult, ExportError>
where
    F: FnMut(f32) + Send,
{
    let never_cancel = Arc::new(AtomicBool::new(false));
    execute_export_cancellable(ffmpeg_exe, req, never_cancel, on_progress)
}

/// Runs FFmpeg export with cooperative instant cancellation (kills FFmpeg and removes temp output).
pub fn execute_export_cancellable<F>(
    ffmpeg_exe: &Path,
    req: &ExportRequest,
    cancel_flag: Arc<AtomicBool>,
    on_progress: F,
) -> Result<ExportResult, ExportError>
where
    F: FnMut(f32) + Send,
{
    execute_export_cancellable_with_priority(ffmpeg_exe, req, cancel_flag, true, on_progress)
}

/// Like `execute_export_cancellable`, allowing background jobs (pre-bake) to run at `BELOW_NORMAL_PRIORITY_CLASS`.
pub fn execute_export_cancellable_with_priority<F>(
    ffmpeg_exe: &Path,
    req: &ExportRequest,
    cancel_flag: Arc<AtomicBool>,
    normal_priority: bool,
    mut on_progress: F,
) -> Result<ExportResult, ExportError>
where
    F: FnMut(f32) + Send,
{
    if cancel_flag.load(Ordering::Relaxed) {
        return Err(ExportError::Cancelled);
    }

    let kept = resolve_kept_segments(&req.timeline)?;
    let cutout_plan = resolve_cutout_plan(req.source_width, req.source_height, &req.cutouts);
    let zoom_overlays = resolve_zoom_overlays(req.source_width, req.source_height, &req.zoom_overlays);
    let (eff_w, eff_h) = cutout_plan
        .crop
        .map(|(cw, ch, _, _)| (cw, ch))
        .unwrap_or((req.source_width, req.source_height));
    let has_overlays =
        cutout_plan.crop.is_some() || !cutout_plan.drawboxes.is_empty() || !zoom_overlays.is_empty();
    let source_bytes = std::fs::metadata(&req.input_path).map(|m| m.len()).unwrap_or(0);
    // An unedited clip already under the size limit must not be re-encoded (and inflated) to fill it.
    let already_fits = source_bytes > 0
        && !has_overlays
        && is_uncut_full(&kept, &req.timeline)
        && req.target_mb.is_some_and(|mb| {
            (0.5..=4096.0).contains(&mb) && source_bytes as f64 <= mb * 970_000.0
        });
    let mut plan = compute_compression_plan(
        &kept,
        &req.audio_tracks,
        if already_fits { None } else { req.target_mb },
        req.allow_auto_downscale,
        eff_w,
        eff_h,
        req.source_fps,
        &req.timeline,
    )?;
    if has_overlays {
        plan.stream_copy = false;
        plan.video_copy = false;
    }
    if let Some(src) = source_kbps(source_bytes, req.timeline.total_duration) {
        plan.video_kbps = plan.video_kbps.map(|v| v.min(src.max(150)));
        plan.max_video_kbps = plan.max_video_kbps.max(src).min(100_000);
    }

    let input_path = PathBuf::from(&req.input_path);
    let output_path = PathBuf::from(&req.output_path);
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4");
    let tmp_path = crate::sys::unique_temp_path(&output_path, "export", 1, ext);
    let mut tmp_guard = crate::sys::TempFileGuard::from_paths(vec![tmp_path.clone()]);
    let max_reported = std::sync::Mutex::new(0.0_f32);
    let mut report_monotonic = |p: f32| {
        let clamped = p.clamp(0.0, 1.0);
        let mut guard = max_reported.lock().unwrap_or_else(|e| e.into_inner());
        if clamped >= *guard {
            *guard = clamped;
            on_progress(clamped);
        }
    };

    let use_real_two_pass =
        req.use_cpu_two_pass && plan.video_kbps.is_some() && !plan.stream_copy;
    // Separate guard that is never disarmed so x264 pass logfiles are always cleaned up on
    // success, failure, and cancellation.
    let mut pass_log_guard = crate::sys::TempFileGuard::new();

    if use_real_two_pass {
        let pass_log_prefix = crate::sys::unique_temp_path_in_dir(
            &std::env::temp_dir(),
            "x264pass",
            "log",
            1,
            "log",
        );
        let prefix_str = pass_log_prefix.to_string_lossy().to_string();
        pass_log_guard.track(pass_log_prefix.clone());
        for suffix in ["-0.log", "-0.log.temp", "-0.log.mbtree", "-0.log.mbtree.temp"] {
            pass_log_guard.track(PathBuf::from(format!("{prefix_str}{suffix}")));
        }

        let pass1_args = build_ffmpeg_export_args_with_pass(
            &input_path,
            &tmp_path,
            &kept,
            &req.audio_tracks,
            &plan,
            true,
            None,
            Some(&cutout_plan),
            &zoom_overlays,
            TwoPassMode::Pass1 {
                log_prefix: &pass_log_prefix,
            },
        );
        let mut pass1_progress = |p: f32| {
            report_monotonic(p.clamp(0.0, 1.0) * 0.45);
        };
        run_ffmpeg_with_progress(
            ffmpeg_exe,
            &pass1_args,
            plan.kept_duration_secs,
            &cancel_flag,
            normal_priority,
            &mut pass1_progress,
        )?;

        if cancel_flag.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }

        let pass2_args = build_ffmpeg_export_args_with_pass(
            &input_path,
            &tmp_path,
            &kept,
            &req.audio_tracks,
            &plan,
            true,
            None,
            Some(&cutout_plan),
            &zoom_overlays,
            TwoPassMode::Pass2 {
                log_prefix: &pass_log_prefix,
            },
        );
        let mut pass2_progress = |p: f32| {
            report_monotonic(0.45 + p.clamp(0.0, 1.0) * 0.45);
        };
        run_ffmpeg_with_progress(
            ffmpeg_exe,
            &pass2_args,
            plan.kept_duration_secs,
            &cancel_flag,
            normal_priority,
            &mut pass2_progress,
        )?;
    } else {
        let args = build_ffmpeg_export_args_with_pass(
            &input_path,
            &tmp_path,
            &kept,
            &req.audio_tracks,
            &plan,
            req.use_cpu_two_pass,
            None,
            Some(&cutout_plan),
            &zoom_overlays,
            TwoPassMode::None,
        );

        run_ffmpeg_with_progress(
            ffmpeg_exe,
            &args,
            plan.kept_duration_secs,
            &cancel_flag,
            normal_priority,
            &mut report_monotonic,
        )?;
    }

    if cancel_flag.load(Ordering::Relaxed) {
        return Err(ExportError::Cancelled);
    }

    let mut actual_bytes = std::fs::metadata(&tmp_path)?.len();
    let mut retried_for_size = false;

    if let (Some(target_bytes), Some(vk)) = (plan.target_bytes, plan.video_kbps) {
        if actual_bytes > target_bytes {
            let retry_vk = compute_overshoot_retry_kbps(vk, actual_bytes, target_bytes);
            if retry_vk < vk {
                retried_for_size = true;
                let retry_args = build_ffmpeg_export_args(
                    &input_path,
                    &tmp_path,
                    &kept,
                    &req.audio_tracks,
                    &plan,
                    req.use_cpu_two_pass,
                    Some(retry_vk),
                    Some(&cutout_plan),
                    &zoom_overlays,
                );
                let mut retry_progress = |p: f32| {
                    report_monotonic(0.90 + p.clamp(0.0, 1.0) * 0.09);
                };
                run_ffmpeg_with_progress(
                    ffmpeg_exe,
                    &retry_args,
                    plan.kept_duration_secs,
                    &cancel_flag,
                    normal_priority,
                    &mut retry_progress,
                )?;
                actual_bytes = std::fs::metadata(&tmp_path)?.len();
            }
        }
    }

    if cancel_flag.load(Ordering::Relaxed) {
        return Err(ExportError::Cancelled);
    }

    crate::sys::replace_file_atomically(&tmp_path, &output_path)?;
    tmp_guard.disarm();
    report_monotonic(1.0);

    Ok(ExportResult {
        output_path: output_path.to_string_lossy().to_string(),
        bytes_written: actual_bytes,
        kept_duration_secs: plan.kept_duration_secs,
        retried_for_size,
        plan,
        copy_error: None,
    })
}

fn run_ffmpeg_with_progress<F>(
    ffmpeg_exe: &Path,
    args: &[String],
    total_duration_secs: f64,
    cancel_flag: &Arc<AtomicBool>,
    normal_priority: bool,
    on_progress: &mut F,
) -> Result<(), ExportError>
where
    F: FnMut(f32) + Send,
{
    let mut child = crate::sys::spawn_managed(
        crate::sys::hidden_command_with_priority(ffmpeg_exe, normal_priority)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;

    // Drain stderr on a small thread so FFmpeg never deadlocks on a full stderr pipe
    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        })
    });

    // Read progress lines on a scoped thread while polling cancel_flag every 40ms
    let stdout_pipe = child.stdout.take();
    let total_us = (total_duration_secs * 1_000_000.0).max(1.0);
    let mut cancelled = false;
    let mut exit_status = None;

    std::thread::scope(|s| {
        if let Some(stdout) = stdout_pipe {
            s.spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(val) = line.strip_prefix("out_time_us=") {
                        if let Ok(us) = val.trim().parse::<f64>() {
                            let pct = (us / total_us).clamp(0.0, 0.99) as f32;
                            on_progress(pct);
                        }
                    }
                }
            });
        }

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                cancelled = true;
                break;
            }
            match child.try_wait() {
                Ok(Some(st)) => {
                    exit_status = Some(st);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    });

    let stderr_text = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if cancelled {
        return Err(ExportError::Cancelled);
    }

    let status = match exit_status {
        Some(st) => st,
        None => child.wait()?,
    };
    if !status.success() {
        return Err(ExportError::FfmpegFailed(stderr_text));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resolve_sidecar_binary;
    use std::process::Command;
    use tempfile::tempdir;

    fn sample_tracks() -> Vec<AudioTrackMix> {
        vec![
            AudioTrackMix {
                track_index: 0,
                label: "Game/System".into(),
                muted: false,
                volume: 1.0,
            },
            AudioTrackMix {
                track_index: 1,
                label: "Mic".into(),
                muted: false,
                volume: 1.0,
            },
            AudioTrackMix {
                track_index: 2,
                label: "Voice App".into(),
                muted: true,
                volume: 1.0,
            },
        ]
    }

    #[test]
    fn test_resolve_kept_segments_merges_overlaps_and_clamps_bounds() {
        let tl = EditTimeline {
            total_duration: 20.0,
            trim_start: 2.0,
            trim_end: 18.0,
            cuts: vec![
                TimeRange { start: 5.0, end: 8.0 },
                TimeRange { start: 7.0, end: 10.0 }, // overlaps
                TimeRange { start: 0.0, end: 3.0 },  // clamps to trim_start=2..3
            ],
        };
        let kept = resolve_kept_segments(&tl).unwrap();
        assert_eq!(
            kept,
            vec![
                TimeRange { start: 3.0, end: 5.0 },
                TimeRange { start: 10.0, end: 18.0 },
            ]
        );
    }

    #[test]
    fn test_compression_plan_fits_20mb_budget_and_steps_down_bpp() {
        // 150s clip into 20 MB -> ~1040 kbps total -> BPP at 1080p60 is tiny -> must step down!
        let segs = vec![TimeRange { start: 0.0, end: 150.0 }];
        let tl = EditTimeline {
            total_duration: 150.0,
            trim_start: 0.0,
            trim_end: 150.0,
            cuts: vec![],
        };
        let plan = compute_compression_plan(
            &segs,
            &sample_tracks(),
            Some(20.0),
            true,
            1920,
            1080,
            60.0,
            &tl,
        )
        .unwrap();

        assert_eq!(plan.target_bytes, Some(20_000_000));
        assert!(plan.video_kbps.unwrap() < 1000);
        assert!(plan.output_height <= 720, "expected BPP step-down, got {}p", plan.output_height);
        assert!(plan.audio_kbps <= 96);
    }

    #[test]
    fn test_compression_plan_handles_muted_audio_and_extreme_durations() {
        let mut tracks = sample_tracks();
        for t in &mut tracks {
            t.muted = true;
        }
        let segs = vec![TimeRange { start: 0.0, end: 300.0 }];
        let tl = EditTimeline {
            total_duration: 300.0,
            trim_start: 0.0,
            trim_end: 300.0,
            cuts: vec![],
        };
        let plan = compute_compression_plan(
            &segs,
            &tracks,
            Some(10.0),
            true,
            1920,
            1080,
            60.0,
            &tl,
        )
        .unwrap();

        assert!(plan.all_audio_muted);
        assert_eq!(plan.audio_kbps, 0);
        assert!(plan.video_kbps.unwrap() >= 150);
    }

    #[test]
    fn test_bpp_downscale_preserves_ultrawide_aspect_ratio() {
        let segs = vec![TimeRange { start: 0.0, end: 120.0 }];
        let tl = EditTimeline {
            total_duration: 120.0,
            trim_start: 0.0,
            trim_end: 120.0,
            cuts: vec![],
        };
        let plan = compute_compression_plan(
            &segs,
            &sample_tracks(),
            Some(15.0),
            true,
            2560,
            1080,
            60.0,
            &tl,
        )
        .unwrap();

        let src_ar = 2560.0 / 1080.0;
        let out_ar = (plan.output_width as f64) / (plan.output_height as f64);
        assert!(
            (src_ar - out_ar).abs() < 0.02,
            "ultrawide aspect ratio distorted: {src_ar} vs {out_ar} ({}x{})",
            plan.output_width,
            plan.output_height
        );
    }

    #[test]
    fn test_overshoot_correction_scales_bitrate_below_target() {
        let retry = compute_overshoot_retry_kbps(2000, 21_500_000, 20_000_000);
        assert!(retry < 1800 && retry >= 100);
    }

    fn uncut(total: f64) -> (Vec<TimeRange>, EditTimeline) {
        (
            vec![TimeRange { start: 0.0, end: total }],
            EditTimeline {
                total_duration: total,
                trim_start: 0.0,
                trim_end: total,
                cuts: vec![],
            },
        )
    }

    #[test]
    fn test_uncut_multi_track_export_copies_video_and_mixes_audio() {
        let (segs, tl) = uncut(10.0);
        let tracks = sample_tracks();
        let plan =
            compute_compression_plan(&segs, &tracks, None, false, 1920, 1080, 60.0, &tl).unwrap();
        assert!(plan.video_copy && !plan.stream_copy);
        let args = build_ffmpeg_export_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &segs,
            &tracks,
            &plan,
            false,
            None,
            None,
            &[],
        )
        .join(" ");
        assert!(args.contains("-c:v copy"), "{args}");
        assert!(args.contains("amix=inputs=2"), "{args}");

        // Any cut needs new frames
        let cut = vec![TimeRange { start: 0.0, end: 4.0 }];
        let plan =
            compute_compression_plan(&cut, &tracks, None, false, 1920, 1080, 60.0, &tl).unwrap();
        assert!(!plan.video_copy && !plan.stream_copy);
    }

    #[test]
    fn test_120_fps_steps_down_to_60_before_30() {
        let (segs, tl) = uncut(30.0);
        let fps_for = |mb: Option<f64>| {
            compute_compression_plan(&segs, &[], mb, true, 1920, 1080, 120.0, &tl)
                .unwrap()
        };
        assert_eq!(fps_for(None).output_fps, 120.0);
        let seen: Vec<(u32, f64)> = (5..=100)
            .rev()
            .map(|mb| fps_for(Some(mb as f64)))
            .map(|p| (p.output_height, p.output_fps))
            .collect();
        assert!(seen.contains(&(1080, 60.0)), "{seen:?}");
        let first_60 = seen.iter().position(|s| s.1 == 60.0).unwrap();
        let first_30 = seen.iter().position(|s| s.1 == 30.0).unwrap();
        assert!(first_60 < first_30, "{seen:?}");
    }

    #[test]
    fn test_ffmpeg_filter_graph_includes_pts_reset_and_normalize_zero() {
        let segs = vec![
            TimeRange { start: 0.0, end: 2.0 },
            TimeRange { start: 4.0, end: 6.0 },
        ];
        let tl = EditTimeline {
            total_duration: 6.0,
            trim_start: 0.0,
            trim_end: 6.0,
            cuts: vec![TimeRange { start: 2.0, end: 4.0 }],
        };
        let tracks = sample_tracks();
        let plan = compute_compression_plan(
            &segs,
            &tracks,
            Some(5.0),
            false,
            1920,
            1080,
            60.0,
            &tl,
        )
        .unwrap();

        let args = build_ffmpeg_export_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &segs,
            &tracks,
            &plan,
            false,
            None,
            None,
            &[],
        );
        let joined = args.join(" ");
        assert!(joined.contains("setpts=PTS-STARTPTS"));
        assert!(joined.contains("asetpts=PTS-STARTPTS"));
        assert!(joined.contains("amix=inputs=2:duration=longest:dropout_transition=0:normalize=0"));
        assert!(joined.contains("-maxrate"));
        assert!(joined.contains("-bufsize"));
        assert!(joined.contains("h264_nvenc"));
    }

    #[test]
    fn test_synthetic_ffmpeg_multi_cut_and_target_mb_export() {
        let ffmpeg = resolve_sidecar_binary("ffmpeg");
        let ffprobe = resolve_sidecar_binary("ffprobe");
        assert!(ffmpeg.exists() && ffprobe.exists());

        let dir = tempdir().unwrap();
        let input = dir.path().join("synthetic_3track.mp4");
        let output = dir.path().join("exported_2mb.mp4");

        // Generate 6s 1080p60 video + 3 distinct audio tone tracks
        let status = Command::new(&ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1920x1080:rate=60:duration=6",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=6",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=6",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1320:sample_rate=48000:duration=6",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-map",
                "3:a",
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p1",
                "-b:v",
                "8M",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
            ])
            .arg(&input)
            .status()
            .unwrap();
        assert!(status.success(), "failed to generate synthetic 3-track clip");

        let req = ExportRequest {
            input_path: input.to_string_lossy().to_string(),
            output_path: output.to_string_lossy().to_string(),
            timeline: EditTimeline {
                total_duration: 6.0,
                trim_start: 0.0,
                trim_end: 6.0,
                cuts: vec![TimeRange { start: 2.0, end: 4.0 }],
            },
            audio_tracks: sample_tracks(),
            target_mb: Some(2.0),
            allow_auto_downscale: true,
            use_cpu_two_pass: false,
            source_width: 1920,
            source_height: 1080,
            source_fps: 60.0,
            cutouts: Vec::new(),
            zoom_overlays: Vec::new(),
        };

        let mut last_pct = 0.0f32;
        let res = execute_export(&ffmpeg, &req, |p| last_pct = p).unwrap();
        assert_eq!(last_pct, 1.0);
        assert!(
            res.bytes_written <= 2_000_000,
            "exported size {} exceeded 2,000,000 bytes!",
            res.bytes_written
        );
        assert!(res.bytes_written > 100_000, "exported file unexpectedly tiny");

        // Verify exact trimmed duration via ffprobe (~4.0s)
        let probe = Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&output)
            .output()
            .unwrap();
        let dur: f64 = String::from_utf8_lossy(&probe.stdout).trim().parse().unwrap();
        assert!((dur - 4.0).abs() < 0.25, "expected ~4.0s duration, got {dur}");
    }

    #[test]
    fn test_resolve_cutout_plan_auto_crops_full_sides_and_keeps_interior_boxes() {
        let cutouts = vec![
            // Full-height left sidebar cutout (0%..20%) -> auto-crops left 384px
            CutoutRect { x: 0.0, y: 0.0, w: 0.2, h: 1.0 },
            // Interior box at center (50%..60%, 40%..50%) -> black drawbox translated into cropped space
            CutoutRect { x: 0.5, y: 0.4, w: 0.1, h: 0.1 },
        ];
        let plan = resolve_cutout_plan(1920, 1080, &cutouts);
        assert_eq!(plan.crop, Some((1536, 1080, 384, 0)));
        assert_eq!(plan.drawboxes.len(), 1);
        // 50% of 1920 = 960 -> minus 384 crop offset = 576
        assert_eq!(plan.drawboxes[0], (576, 432, 192, 108));
    }

    #[test]
    fn test_resolve_zoom_overlays_clamps_and_evens() {
        let overlays = vec![
            ZoomOverlay {
                src: CutoutRect { x: 0.0, y: 0.0, w: 0.1, h: 0.1 },
                dst: CutoutRect { x: 0.25, y: 0.25, w: 0.4, h: 0.4 },
            },
            // Degenerate tiny box -> skipped
            ZoomOverlay {
                src: CutoutRect { x: 0.5, y: 0.5, w: 0.001, h: 0.001 },
                dst: CutoutRect { x: 0.5, y: 0.5, w: 0.1, h: 0.1 },
            },
            // Out-of-bounds dst -> clamped inside frame
            ZoomOverlay {
                src: CutoutRect { x: 0.8, y: 0.8, w: 0.5, h: 0.5 },
                dst: CutoutRect { x: 0.7, y: 0.7, w: 0.5, h: 0.5 },
            },
        ];
        let resolved = resolve_zoom_overlays(1920, 1080, &overlays);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].sx, 0);
        assert_eq!(resolved[0].sy, 0);
        assert_eq!(resolved[0].sw, 192);
        assert_eq!(resolved[0].sh, 108);
        assert_eq!(resolved[0].dx, 480);
        assert_eq!(resolved[0].dy, 270);
        assert_eq!(resolved[0].dw, 768);
        assert_eq!(resolved[0].dh, 432);
        assert!(resolved[1].sx + resolved[1].sw <= 1920);
        assert!(resolved[1].sy + resolved[1].sh <= 1080);
        assert!(resolved[1].dx + resolved[1].dw <= 1920);
        assert!(resolved[1].dy + resolved[1].dh <= 1080);
    }

    #[test]
    fn test_build_ffmpeg_export_args_with_zoom_overlays() {
        let tl = EditTimeline {
            total_duration: 10.0,
            trim_start: 0.0,
            trim_end: 10.0,
            cuts: Vec::new(),
        };
        let segs = resolve_kept_segments(&tl).unwrap();
        let tracks = sample_tracks();
        let mut plan = compute_compression_plan(
            &segs,
            &tracks,
            None,
            false,
            1920,
            1080,
            60.0,
            &tl,
        )
        .unwrap();
        // Even if plan originally requested stream_copy, zoom overlays must force re-encode
        plan.stream_copy = true;
        let zooms = resolve_zoom_overlays(
            1920,
            1080,
            &[ZoomOverlay {
                src: CutoutRect { x: 0.0, y: 0.0, w: 0.1, h: 0.1 },
                dst: CutoutRect { x: 0.25, y: 0.25, w: 0.2, h: 0.2 },
            }],
        );
        let args = build_ffmpeg_export_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &segs,
            &tracks,
            &plan,
            false,
            None,
            None,
            &zooms,
        );
        let joined = args.join(" ");
        assert!(!joined.contains("-c copy"));
        assert!(joined.contains("split=2[zb0][zs0]"));
        assert!(joined.contains("[zs0]crop=192:108:0:0,scale=384:216:flags=lanczos[z0]"));
        assert!(joined.contains("[zb0][z0]overlay=x=480:y=270[vout]"));
    }

    #[test]
    fn test_build_ffmpeg_export_args_zoom_cutout_multi_segment() {
        let tl = EditTimeline {
            total_duration: 10.0,
            trim_start: 0.0,
            trim_end: 10.0,
            cuts: vec![TimeRange { start: 3.0, end: 5.0 }],
        };
        let segs = resolve_kept_segments(&tl).unwrap();
        let tracks = sample_tracks();
        let plan = compute_compression_plan(
            &segs,
            &tracks,
            None,
            false,
            1536,
            1080,
            60.0,
            &tl,
        )
        .unwrap();
        let cutout_plan = resolve_cutout_plan(
            1920,
            1080,
            &[
                CutoutRect { x: 0.0, y: 0.0, w: 0.2, h: 1.0 },
                CutoutRect { x: 0.5, y: 0.4, w: 0.1, h: 0.1 },
            ],
        );
        let zooms = resolve_zoom_overlays(
            1920,
            1080,
            &[ZoomOverlay {
                src: CutoutRect { x: 0.0, y: 0.0, w: 0.1, h: 0.1 },
                dst: CutoutRect { x: 0.3, y: 0.2, w: 0.2, h: 0.2 },
            }],
        );
        let args = build_ffmpeg_export_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &segs,
            &tracks,
            &plan,
            false,
            None,
            Some(&cutout_plan),
            &zooms,
        );
        let joined = args.join(" ");
        assert!(joined.contains("[v0][v1]concat=n=2:v=1:a=0[vbase]"));
        let interior_pos = joined
            .find("drawbox=x=960:y=432:w=192:h=108:color=black:t=fill")
            .unwrap();
        let edge_pos = joined
            .find("drawbox=x=0:y=0:w=384:h=1080:color=black:t=fill")
            .unwrap();
        let split_pos = joined.find("[vredacted]split=2[zb0][zs0]").unwrap();
        let overlay_pos = joined.find("[zb0][z0]overlay=x=576:y=216[zb1]").unwrap();
        let crop_pos = joined.find("[zb1]crop=1536:1080:384:0[vout]").unwrap();
        assert!(interior_pos < split_pos);
        assert!(edge_pos < split_pos);
        assert!(overlay_pos < crop_pos);
    }

    #[test]
    fn test_edge_crop_redaction_boxes_all_four_edges() {
        let boxes = compute_edge_crop_redaction_boxes(1920, 1080, (1520, 880, 100, 50));
        assert_eq!(
            boxes,
            vec![
                (0, 0, 100, 1080),
                (1620, 0, 300, 1080),
                (0, 0, 1920, 50),
                (0, 930, 1920, 150),
            ]
        );
    }

    #[test]
    fn test_build_args_two_pass_target_mb_and_crf_passthrough() {
        let tl = EditTimeline {
            total_duration: 10.0,
            trim_start: 0.0,
            trim_end: 10.0,
            cuts: Vec::new(),
        };
        let segs = resolve_kept_segments(&tl).unwrap();
        let tracks = sample_tracks();
        let mb_plan = compute_compression_plan(
            &segs, &tracks, Some(5.0), false, 1920, 1080, 60.0, &tl,
        )
        .unwrap();
        let prefix = Path::new("C:\\Temp\\x264pass_test");

        let p1 = build_ffmpeg_export_args_with_pass(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &segs,
            &tracks,
            &mb_plan,
            true,
            None,
            None,
            &[],
            TwoPassMode::Pass1 { log_prefix: prefix },
        )
        .join(" ");
        assert!(p1.contains("-pass 1 -passlogfile"));
        assert!(p1.contains("-an"));
        assert!(!p1.contains("[aout]"));
        assert!(p1.contains("-f null"));
        assert!(!p1.contains("+faststart"));

        let p2 = build_ffmpeg_export_args_with_pass(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &segs,
            &tracks,
            &mb_plan,
            true,
            None,
            None,
            &[],
            TwoPassMode::Pass2 { log_prefix: prefix },
        )
        .join(" ");
        assert!(p2.contains("-pass 2 -passlogfile"));
        assert!(p2.contains("[aout]"));
        assert!(p2.contains("+faststart"));

        let mut crf_plan = mb_plan.clone();
        crf_plan.video_kbps = None;
        crf_plan.stream_copy = false;
        let crf = build_ffmpeg_export_args_with_pass(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &segs,
            &tracks,
            &crf_plan,
            true,
            None,
            None,
            &[],
            TwoPassMode::None,
        )
        .join(" ");
        assert!(crf.contains("-crf 23"));
        assert!(!crf.contains("-pass "));
    }

    #[test]
    fn test_opposing_edge_cutouts_fall_back_to_drawboxes() {
        let plan = resolve_cutout_plan(
            1920,
            1080,
            &[
                CutoutRect { x: 0.0, y: 0.0, w: 0.5, h: 1.0 },
                CutoutRect { x: 0.5, y: 0.0, w: 0.5, h: 1.0 },
            ],
        );
        assert!(plan.crop.is_none());
        assert_eq!(plan.drawboxes.len(), 2);
    }

    #[test]
    fn test_resolve_kept_segments_rejects_nan_trim() {
        let tl = EditTimeline {
            total_duration: 10.0,
            trim_start: f64::NAN,
            trim_end: 10.0,
            cuts: vec![],
        };
        assert!(resolve_kept_segments(&tl).is_err());
    }
}
