import { describe, expect, it } from "vitest";
import {
  computeCroppedZoom,
  computeMovedRect,
  computeResizedRect,
  magnifiedRect,
  MIN_REGION_SIZE,
  snapEdge,
} from "./regionGeometry";

describe("regionGeometry", () => {
  it("snaps values near 0 and 1", () => {
    expect(snapEdge(0.01)).toBe(0);
    expect(snapEdge(0.025)).toBe(0);
    expect(snapEdge(0.5)).toBe(0.5);
    expect(snapEdge(0.975)).toBe(1);
    expect(snapEdge(0.99)).toBe(1);
  });

  it("moves and clamps within frame while snapping to edges", () => {
    const orig = { x: 0.2, y: 0.2, w: 0.3, h: 0.25 };
    const snapped = computeMovedRect(orig, -0.19, 0.1);
    expect(snapped.x).toBe(0);
    expect(snapped.y).toBeCloseTo(0.3, 6);
    expect(snapped.w).toBeCloseTo(0.3, 6);
    expect(snapped.h).toBeCloseTo(0.25, 6);

    const clamped = computeMovedRect(orig, 0.6, 0.6);
    expect(clamped.x).toBeCloseTo(0.7, 6);
    expect(clamped.y).toBeCloseTo(0.75, 6);
    expect(clamped.w).toBeCloseTo(0.3, 6);
    expect(clamped.h).toBeCloseTo(0.25, 6);
  });

  it("resizes freely and enforces minimum size", () => {
    const orig = { x: 0.2, y: 0.2, w: 0.3, h: 0.2 };
    const grown = computeResizedRect(orig, "se", 0.8, 0.6);
    expect(grown.x).toBeCloseTo(0.2, 6);
    expect(grown.y).toBeCloseTo(0.2, 6);
    expect(grown.w).toBeCloseTo(0.6, 6);
    expect(grown.h).toBeCloseTo(0.4, 6);

    // Shrinking past opposite edge stops at MIN_REGION_SIZE
    const shrunk = computeResizedRect(orig, "se", 0.05, 0.05);
    expect(shrunk.w).toBeCloseTo(MIN_REGION_SIZE, 6);
    expect(shrunk.h).toBeCloseTo(MIN_REGION_SIZE, 6);

    // Expanding past 0..1 clamps cleanly
    const clamped = computeResizedRect(orig, "nw", -0.5, -0.5);
    expect(clamped.x).toBe(0);
    expect(clamped.y).toBe(0);
    expect(clamped.w).toBeCloseTo(0.5, 6);
    expect(clamped.h).toBeCloseTo(0.4, 6);
  });

  it("scales uniformly from center when fromCenter (Ctrl) is held", () => {
    const orig = { x: 0.4, y: 0.4, w: 0.2, h: 0.1 }; // center (0.5, 0.45)
    const scaled = computeResizedRect(orig, "e", 0.7, 0.45, MIN_REGION_SIZE, {
      fromCenter: true,
    });
    // Doubling half-width doubles width AND height symmetrically around (0.5, 0.45)
    expect(scaled.w).toBeCloseTo(0.4, 6);
    expect(scaled.h).toBeCloseTo(0.2, 6);
    expect(scaled.x + scaled.w / 2).toBeCloseTo(0.5, 6);
    expect(scaled.y + scaled.h / 2).toBeCloseTo(0.45, 6);

    // Dragging way past border keeps aspect ratio and stays inside 0..1
    const capped = computeResizedRect(orig, "se", 1.0, 1.0, MIN_REGION_SIZE, {
      fromCenter: true,
    });
    expect(capped.w / capped.h).toBeCloseTo(orig.w / orig.h, 6);
    expect(capped.x).toBeGreaterThanOrEqual(-1e-9);
    expect(capped.y).toBeGreaterThanOrEqual(-1e-9);
    expect(capped.x + capped.w).toBeLessThanOrEqual(1 + 1e-9);
    expect(capped.y + capped.h).toBeLessThanOrEqual(1 + 1e-9);
  });

  it("locks aspect ratio anchored to opposite corner when keepAspect (Shift) is held", () => {
    const orig = { x: 0.2, y: 0.2, w: 0.2, h: 0.1 }; // AR = 2:1
    const scaled = computeResizedRect(orig, "se", 0.6, 0.25, MIN_REGION_SIZE, {
      keepAspect: true,
    });
    expect(scaled.x).toBeCloseTo(0.2, 6);
    expect(scaled.y).toBeCloseTo(0.2, 6);
    expect(scaled.w).toBeCloseTo(0.4, 6);
    expect(scaled.h).toBeCloseTo(0.2, 6);

    // Clamping at right edge preserves 2:1 ratio
    const clamped = computeResizedRect(orig, "se", 1.0, 1.0, MIN_REGION_SIZE, {
      keepAspect: true,
    });
    expect(clamped.x).toBeCloseTo(0.2, 6);
    expect(clamped.y).toBeCloseTo(0.2, 6);
    expect(clamped.w / clamped.h).toBeCloseTo(2.0, 6);
    expect(clamped.x + clamped.w).toBeLessThanOrEqual(1 + 1e-9);
    expect(clamped.y + clamped.h).toBeLessThanOrEqual(1 + 1e-9);
  });

  it("resets prior stretching to true targetAspect when Alt is held", () => {
    // Stretched 4:1 box (0.4 x 0.1) whose true source ratio is 1:1
    const stretched = { x: 0.3, y: 0.4, w: 0.4, h: 0.1 };
    const reset = computeResizedRect(stretched, "se", 0.7, 0.7, MIN_REGION_SIZE, {
      targetAspect: 1.0,
    });
    expect(reset.w / reset.h).toBeCloseTo(1.0, 6);
    expect(reset.x + reset.w / 2).toBeCloseTo(0.5, 6);
    expect(reset.y + reset.h / 2).toBeCloseTo(0.45, 6);
  });

  it("crops zoom src and dst proportionally without stretching", () => {
    const src = { x: 0.2, y: 0.2, w: 0.2, h: 0.2 };
    const dst = { x: 0.2, y: 0.2, w: 0.4, h: 0.4 }; // 2x zoomed
    // Pulling right edge inward to halfway trims the right half of src and dst
    const cropped = computeCroppedZoom(src, dst, "e", 0.4, 0.4);
    expect(cropped.dst.x).toBeCloseTo(0.2, 6);
    expect(cropped.dst.w).toBeCloseTo(0.2, 6);
    expect(cropped.src.x).toBeCloseTo(0.2, 6);
    expect(cropped.src.w).toBeCloseTo(0.1, 6);
    // Zoom scale stays 2.0x (no stretching)
    expect(cropped.dst.w / cropped.src.w).toBeCloseTo(2.0, 6);
    expect(cropped.dst.h / cropped.src.h).toBeCloseTo(2.0, 6);
  });
});

describe("magnifiedRect", () => {
  it("magnifies around the drawn spot, keeps its shape and stays inside the frame", () => {
    const small = magnifiedRect({ x: 0.4, y: 0.4, w: 0.2, h: 0.2 });
    expect(small.w).toBeCloseTo(0.5);
    expect(small.x).toBeCloseTo(0.25);
    const corner = magnifiedRect({ x: 0.8, y: 0.8, w: 0.2, h: 0.1 });
    expect(corner.x + corner.w).toBeLessThanOrEqual(1);
    expect(corner.y + corner.h).toBeLessThanOrEqual(1);
    expect(corner.w / corner.h).toBeCloseTo(2);
    expect(magnifiedRect({ x: 0, y: 0, w: 1, h: 1 })).toEqual({ x: 0, y: 0, w: 1, h: 1 });
  });
});
