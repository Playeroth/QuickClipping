import { describe, expect, it } from "vitest";
import {
  changeCaptureFormat,
  estimateBufferMb,
  formatClipLength,
  estimateVideoLoad,
  formatRam,
  recommendedBitrateKbps,
  recordedMonitors,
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
  it("counts the monitors being recorded", () => {
    const main = { id: "A", number: 1, x: 0, y: 0, width: 1920, height: 1080 };
    const wide = { id: "B", number: 2, x: 1920, y: 0, width: 3440, height: 1440 };
    const pick = (captureSource: "game" | "monitor" | "allSeparate", captureMonitor: string | null) =>
      recordedMonitors({ captureSource, captureMonitor }, [main, wide]).map((m) => m.id);
    expect(pick("game", "B")).toEqual([]);
    expect(pick("monitor", null)).toEqual(["A"]);
    expect(pick("monitor", "B")).toEqual(["B"]);
    expect(pick("monitor", "unplugged")).toEqual([]);
    expect(pick("allSeparate", null)).toEqual(["A", "B"]);
    expect(estimateVideoLoad([])).toBe(1);
    expect(estimateVideoLoad([main, main])).toBe(2);
    expect(estimateVideoLoad([wide])).toBeGreaterThan(1.2);
  });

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

  it("estimates buffer memory", () => {
    expect(estimateBufferMb(base)).toBe(303);
    expect(estimateBufferMb({ ...base, bitrateKbps: 32_000, replayBufferSecs: 900 })).toBe(4291);
    expect([245, 3946].map(formatRam)).toEqual(["245 MB", "3.9 GB"]);
  });

  it("formats clip lengths", () => {
    expect([15, 60, 150].map(formatClipLength)).toEqual(["15s", "1 min", "2 min 30s"]);
  });
});
