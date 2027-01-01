import type { AppSettings, VideoQuality } from "../types/ipc";

export const VIDEO_QUALITIES: { value: VideoQuality; label: string; bitrateFactor: number }[] = [
  { value: "compact", label: "Compact (smaller files)", bitrateFactor: 0.6 },
  { value: "standard", label: "Standard", bitrateFactor: 1 },
  { value: "high", label: "High", bitrateFactor: 2 },
  { value: "veryHigh", label: "Very high (largest files)", bitrateFactor: 3.5 },
];

/** Smallest video buffer cap the backend uses; the real one depends on the PC's memory. */
export const MIN_VIDEO_BUFFER_CAP_MB = 1610;
/** Audio is kept uncompressed: 48 kHz stereo for the game and the microphone. */
const AUDIO_KBPS = 2 * 1536;

type CaptureFormat = Pick<
  AppSettings,
  "width" | "height" | "fps" | "videoQuality" | "bitrateKbps" | "replayBufferSecs"
>;

/** Bitrate ceiling that lets a quality level work: 10 Mbps for Standard at 1080p60. */
export function recommendedBitrateKbps(
  format: Pick<CaptureFormat, "width" | "height" | "fps" | "videoQuality">
): number {
  const quality = VIDEO_QUALITIES.find((q) => q.value === format.videoQuality)?.bitrateFactor ?? 1;
  // Larger pictures and extra frames repeat more content, so the cost grows less than linearly
  const pixels = Math.pow((format.width * format.height) / (1920 * 1080), 0.85);
  const frames = Math.pow(format.fps / 60, 0.7);
  const kbps = 10_000 * quality * pixels * frames;
  return Math.min(100_000, Math.max(2_000, Math.round(kbps / 1000) * 1000));
}

/** Applies a format change, moving the bitrate ceiling along unless the user typed their own. */
export function changeCaptureFormat<T extends CaptureFormat>(
  settings: T,
  change: Partial<CaptureFormat>
): T {
  const next = { ...settings, ...change };
  const isAutomatic = settings.bitrateKbps === recommendedBitrateKbps(settings);
  if (isAutomatic || change.videoQuality !== undefined) {
    next.bitrateKbps = recommendedBitrateKbps(next);
  }
  return next;
}

/** Worst-case RAM of the replay buffer, and whether the video cap could shorten a clip. */
export function estimateBuffer(
  format: CaptureFormat,
  videoCapMb: number
): { maxMb: number; mayShorten: boolean } {
  const toMb = (kbps: number) => (kbps * format.replayBufferSecs) / 8 / 1000;
  const videoMb = toMb(format.bitrateKbps);
  return {
    maxMb: Math.round(Math.min(videoMb, videoCapMb) + toMb(AUDIO_KBPS)),
    mayShorten: videoMb > videoCapMb,
  };
}

export function formatRam(mb: number): string {
  return mb >= 1000 ? `${(mb / 1000).toFixed(1)} GB` : `${mb} MB`;
}

export function formatClipLength(secs: number): string {
  const minutes = Math.floor(secs / 60);
  const rest = secs % 60;
  if (minutes === 0) return `${rest}s`;
  return rest === 0 ? `${minutes} min` : `${minutes} min ${rest}s`;
}
