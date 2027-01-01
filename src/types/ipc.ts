import { invoke } from "@tauri-apps/api/core";

export type VideoQuality = "compact" | "standard" | "high" | "veryHigh";

/** What ends up in the picture: the game window, one monitor, or all of them in one or more clips. */
export type CaptureSource = "game" | "monitor" | "allTogether" | "allSeparate";

export interface MonitorInfo {
  id: string;
  /** 1 is the main monitor. */
  number: number;
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface AppSettings {
  clipFolder: string;
  captureSource: CaptureSource;
  /** Monitor to record when captureSource is "monitor"; null is the main one. */
  captureMonitor: string | null;
  replayBufferSecs: number;
  width: number;
  height: number;
  fps: number;
  videoQuality: VideoQuality;
  bitrateKbps: number;
  clipHotkey: string;
  quickEditHotkey: string;
  manualRecordHotkey: string;
  backHotkey: string;
  autoOpenEditor: boolean;
  captureCursor: boolean;
  micEnabled: boolean;
  micDeviceId: string | null;
  bufferOnStartup: boolean;
  launchOnStartup: boolean;
}

export type CaptureState = "idle" | "buffering" | "recording";

export interface CaptureStatus {
  state: CaptureState;
  bufferedSecs: number;
  bufferedMb: number;
  manualRecordingSecs: number;
  lastError: string | null;
  /** Capture runs but Windows delivers no desktop image, so clips would be black. */
  noVideoSignal: boolean;
  /** Only the game is recorded and no game is open: the buffer stands still. */
  waitingForGame: boolean;
}

export interface AudioTrackInfo {
  trackIndex: number;
  label: string;
  previewPath: string | null;
}

export interface ClipInfo {
  id: string;
  path: string;
  fileName: string;
  createdMs: number;
  sizeBytes: number;
  durationSecs: number;
  width: number;
  height: number;
  fps: number;
  thumbnailPath: string | null;
  audioTracks: AudioTrackInfo[];
}

export interface TimeRange {
  start: number;
  end: number;
}

export interface EditTimeline {
  totalDuration: number;
  trimStart: number;
  trimEnd: number;
  cuts: TimeRange[];
}

export interface AudioTrackMix {
  trackIndex: number;
  label: string;
  muted: boolean;
  volume: number;
}

export interface CompressionPlan {
  keptDurationSecs: number;
  targetBytes: number | null;
  videoKbps: number | null;
  audioKbps: number;
  outputWidth: number;
  outputHeight: number;
  outputFps: number;
  bpp: number | null;
  allAudioMuted: boolean;
  streamCopy: boolean;
  /** Video stays untouched; only the audio mix is re-encoded. */
  videoCopy: boolean;
}

export interface CutoutRect {
  /** Normalized 0..1 coordinates relative to source video frame */
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface ZoomOverlay {
  /** Normalized 0..1 source region copied from the main video frame */
  src: CutoutRect;
  /** Normalized 0..1 destination box where the magnified copy is drawn */
  dst: CutoutRect;
}

export interface ExportRequest {
  inputPath: string;
  outputPath: string;
  timeline: EditTimeline;
  audioTracks: AudioTrackMix[];
  targetMb: number | null;
  allowAutoDownscale: boolean;
  useCpuTwoPass: boolean;
  sourceWidth: number;
  sourceHeight: number;
  sourceFps: number;
  cutouts?: CutoutRect[];
  zoomOverlays?: ZoomOverlay[];
}

/**
 * clipboard: a copy ready to paste. saveAs: a file picked in the native dialog. Both keep the
 * original clip. replace: overwrites it.
 */
export type ExportDestination = "clipboard" | "saveAs" | "replace";

export interface ExportResult {
  outputPath: string;
  bytesWritten: number;
  keptDurationSecs: number;
  retriedForSize: boolean;
  plan: CompressionPlan;
  /** Set when the export was saved but could not be copied to the clipboard. */
  copyError?: string | null;
  /** Client-measured elapsed export time in seconds (for status display). */
  exportElapsedSecs?: number;
}

export interface AudioDeviceInfo {
  id: string;
  name: string;
}

export interface OpenQuickEditorPayload {
  path: string;
  pendingId?: string | null;
  isPending: boolean;
  clip?: ClipInfo | null;
}

export interface ClipReadyPayload {
  pendingId?: string | null;
  path: string;
  clip?: ClipInfo | null;
}

/** Builds a Windows WebView2 custom-protocol URL served by `register_asynchronous_uri_scheme_protocol("media")`. */
export function mediaUrl(filePath: string, cacheKey?: string): string {
  const base = `http://media.localhost/file?path=${encodeURIComponent(filePath)}`;
  return cacheKey ? `${base}&v=${encodeURIComponent(cacheKey)}` : base;
}

/** Resolves a clip's poster image, preferring a RAM-cached frame over the disk thumbnail. */
export function getClipPosterUrl(
  clip: Pick<ClipInfo, "thumbnailPath">,
  cachedFrameDataUrl?: string | null
): string | null {
  return cachedFrameDataUrl ?? (clip.thumbnailPath ? mediaUrl(clip.thumbnailPath) : null);
}

export const api = {
  getSettings: () => invoke<AppSettings>("get_settings"),
  getTotalRamMb: () => invoke<number>("get_total_ram_mb"),
  getAppNotice: () => invoke<string | null>("get_app_notice"),
  saveSettings: (settings: AppSettings) => invoke<AppSettings>("save_settings", { settings }),
  startHotkeyCapture: (allowSoloModifier: boolean) =>
    invoke<void>("start_hotkey_capture", { allowSoloModifier }),
  stopHotkeyCapture: () => invoke<void>("stop_hotkey_capture"),
  getCaptureStatus: () => invoke<CaptureStatus>("get_capture_status"),
  startBuffering: () => invoke<CaptureStatus>("start_buffering"),
  stopCapture: () => invoke<CaptureStatus>("stop_capture"),
  toggleManualRecording: () => invoke<CaptureStatus>("toggle_manual_recording"),
  listClips: () => invoke<ClipInfo[]>("list_clips"),
  prepareAudioPreviews: (clipPath: string, clipId: string, trackCount: number) =>
    invoke<string[]>("prepare_audio_previews", { clipPath, clipId, trackCount }),
  getTimelineFilmstrip: (
    clipPath: string,
    clipId: string,
    durationSecs: number,
    frameCount = 20
  ) =>
    invoke<string>("get_timeline_filmstrip", {
      clipPath,
      clipId,
      durationSecs,
      frameCount,
    }),
  getTimelineWaveform: (clipPath: string, clipId: string, trackCount: number) =>
    invoke<string>("get_timeline_waveform", { clipPath, clipId, trackCount }),
  previewCompressionPlan: (params: {
    timeline: EditTimeline;
    audioTracks: AudioTrackMix[];
    targetMb: number | null;
    allowAutoDownscale: boolean;
    sourceWidth: number;
    sourceHeight: number;
    sourceFps: number;
  }) => invoke<CompressionPlan>("preview_compression_plan", params),
  prebakeExport: (req: ExportRequest, signature: string) =>
    invoke<void>("prebake_export", { req, signature }),
  clearPrebake: () => invoke<void>("clear_prebake"),
  exportClip: (req: ExportRequest, destination: ExportDestination, signature?: string) =>
    invoke<ExportResult>("export_clip", { req, destination, signature }),
  cancelExport: () => invoke<void>("cancel_export"),
  copyClipToClipboard: (path: string) => invoke<void>("copy_clip_to_clipboard", { path }),
  deleteClipFile: (path: string) => invoke<void>("delete_clip_file", { path }),
  restoreClipFile: (path: string) => invoke<void>("restore_clip_file", { path }),
  revealClipInExplorer: (path: string) => invoke<void>("reveal_clip_in_explorer", { path }),
  listMonitors: () => invoke<MonitorInfo[]>("list_monitors"),
  listAudioDevices: () => invoke<AudioDeviceInfo[]>("list_audio_devices"),
};
