import type { AppSettings, MonitorInfo, VideoQuality } from "../types/ipc";

export const VIDEO_QUALITIES: { value: VideoQuality; label: string; bitrateFactor: number }[] = [
  { value: "compact", label: "Compact (smaller files)", bitrateFactor: 0.6 },
  { value: "standard", label: "Standard", bitrateFactor: 1 },
  { value: "high", label: "High", bitrateFactor: 2 },
  { value: "veryHigh", label: "Very high (largest files)", bitrateFactor: 3.5 },
];

/** Audio is kept uncompressed, 1536 kbps per track: game, microphone, voice chat and music. */
const AUDIO_KBPS = 4 * 1536;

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

/** Worst-case RAM of the replay buffer in MB. `videoLoad` is how many normal pictures it holds. */
export function estimateBufferMb(format: CaptureFormat, videoLoad = 1): number {
  const kbps = format.bitrateKbps * videoLoad + AUDIO_KBPS;
  return Math.round((kbps * format.replayBufferSecs) / 8 / 1000);
}

/** The monitors that the settings record; empty for the game window or a missing monitor. */
export function recordedMonitors(
  settings: Pick<AppSettings, "captureSource" | "captureMonitor">,
  monitors: MonitorInfo[]
): MonitorInfo[] {
  if (settings.captureSource === "game") return [];
  if (settings.captureSource !== "monitor") return monitors;
  if (settings.captureMonitor === null) return monitors.slice(0, 1);
  return monitors.filter((m) => m.id === settings.captureMonitor);
}

/** How much video the monitors add up to, where 1 is a 16:9 picture in the chosen resolution. */
export function estimateVideoLoad(monitors: MonitorInfo[]): number {
  const loads = monitors.map((m) => {
    const shape = Math.max(m.width, m.height) / Math.min(m.width, m.height) / (16 / 9);
    return Math.max(1, Math.pow(shape, 0.85));
  });
  return Math.max(
    1,
    loads.reduce((sum, load) => sum + load, 0)
  );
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
