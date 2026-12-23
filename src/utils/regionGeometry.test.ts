import { describe, expect, it } from "vitest";
import {
  computeMovedRect,
  computeResizedRect,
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
});
