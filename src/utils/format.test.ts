import { describe, expect, it } from "vitest";
import {
  evaluateMathExpression,
  formatDecimalMb,
  formatTime,
  matchesClipQuery,
} from "./format";

describe("format utilities", () => {
  it("formats time with tenths and decimal MB", () => {
    expect(formatTime(65.4)).toBe("1:05.4");
    expect(formatTime(62.3)).toBe("1:02.3");
    expect(formatTime(62.99)).toBe("1:03.0");
    expect(formatDecimalMb(20_000_000)).toBe("20.0 MB");
  });

  it("matches clip queries with spaces, punctuation, and continuous digits", () => {
    const name = "Clip_d18-m12-y26_01-39-15.mp4";
    expect(matchesClipQuery(name, "18 12")).toBe(true);
    expect(matchesClipQuery(name, "1812")).toBe(true);
    expect(matchesClipQuery(name, "18-12")).toBe(true);
    expect(matchesClipQuery(name, "clip 0139")).toBe(true);
    expect(matchesClipQuery(name, "99")).toBe(false);
  });

  it("evaluates math expressions safely", () => {
    expect(evaluateMathExpression("2+2")).toBe(4);
    expect(evaluateMathExpression("10 * 2.5")).toBe(25);
    expect(evaluateMathExpression("(10 + 6) / 2")).toBe(8);
    expect(evaluateMathExpression("25 - 5")).toBe(20);
    expect(evaluateMathExpression("10 / 0")).toBeNull();
    expect(evaluateMathExpression("abc")).toBeNull();
    expect(evaluateMathExpression("(".repeat(40) + "1" + ")".repeat(40))).toBeNull();
  });
});
