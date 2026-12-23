export interface RegionRect {
  /** Normalized 0..1 coordinates relative to source video frame */
  x: number;
  y: number;
  w: number;
  h: number;
}

export type ResizeEdge = "n" | "s" | "e" | "w" | "nw" | "ne" | "sw" | "se";

export const MIN_REGION_SIZE = 0.015;
export const EDGE_SNAP_EPS = 0.025;

export function snapEdge(v: number): number {
  if (v <= EDGE_SNAP_EPS) return 0;
  if (v >= 1 - EDGE_SNAP_EPS) return 1;
  return v;
}

export function computeMovedRect(orig: RegionRect, dx: number, dy: number): RegionRect {
  const maxX = Math.max(0, 1 - orig.w);
  const maxY = Math.max(0, 1 - orig.h);
  let x = Math.max(0, Math.min(maxX, orig.x + dx));
  let y = Math.max(0, Math.min(maxY, orig.y + dy));
  if (x <= EDGE_SNAP_EPS) x = 0;
  else if (x + orig.w >= 1 - EDGE_SNAP_EPS) x = maxX;
  if (y <= EDGE_SNAP_EPS) y = 0;
  else if (y + orig.h >= 1 - EDGE_SNAP_EPS) y = maxY;
  return { x, y, w: orig.w, h: orig.h };
}

export function computeResizedRect(
  orig: RegionRect,
  edge: ResizeEdge,
  nx: number,
  ny: number,
  minSize: number = MIN_REGION_SIZE
): RegionRect {
  let left = orig.x;
  let top = orig.y;
  let right = orig.x + orig.w;
  let bottom = orig.y + orig.h;
  if (edge.includes("w")) left = Math.min(right - minSize, Math.max(0, nx));
  if (edge.includes("e")) right = Math.max(left + minSize, Math.min(1, nx));
  if (edge.includes("n")) top = Math.min(bottom - minSize, Math.max(0, ny));
  if (edge.includes("s")) bottom = Math.max(top + minSize, Math.min(1, ny));
  return { x: left, y: top, w: right - left, h: bottom - top };
}
