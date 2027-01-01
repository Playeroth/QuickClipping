import { describe, expect, it } from "vitest";
import {
  changeCaptureFormat,
  estimateBuffer,
  formatClipLength,
  formatRam,
  recommendedBitrateKbps,
} from "./captureQuality";

const base = {
  width: 1920,
  height: 1080,
  fps: 60,
  videoQuality: "standard" as const,
  bitrateKbps: 10_000,
  replayBufferSecs: 150,
};

describe("capture quality", () => {
  it("matches the app default and grows with fps, size and quality", () => {
    expect(recommendedBitrateKbps(base)).toBe(10_000);
    expect(recommendedBitrateKbps({ ...base, fps: 120 })).toBe(16_000);
    expect(recommendedBitrateKbps({ ...base, width: 2560, height: 1440 })).toBeGreaterThan(15_000);
    expect(
      recommendedBitrateKbps({ width: 2560, height: 1440, fps: 120, videoQuality: "veryHigh" })
    ).toBeLessThanOrEqual(100_000);
  });

  it("moves an automatic bitrate but keeps a typed one until the quality changes", () => {
    expect(changeCaptureFormat(base, { fps: 120 }).bitrateKbps).toBe(16_000);
    const typed = { ...base, bitrateKbps: 12_345 };
    expect(changeCaptureFormat(typed, { fps: 120 }).bitrateKbps).toBe(12_345);
    expect(changeCaptureFormat(typed, { videoQuality: "high" }).bitrateKbps).toBe(20_000);
  });

  it("estimates buffer memory and flags the limit", () => {
    expect(estimateBuffer(base, 1610)).toEqual({ maxMb: 245, mayShorten: false });
    const long = { ...base, bitrateKbps: 32_000, replayBufferSecs: 900 };
    expect(estimateBuffer(long, 1610)).toEqual({ maxMb: 1956, mayShorten: true });
    expect(estimateBuffer(long, 8000)).toEqual({ maxMb: 3946, mayShorten: false });
    expect([245, 3946].map(formatRam)).toEqual(["245 MB", "3.9 GB"]);
  });

  it("formats clip lengths", () => {
    expect([15, 60, 150].map(formatClipLength)).toEqual(["15s", "1 min", "2 min 30s"]);
  });
});
