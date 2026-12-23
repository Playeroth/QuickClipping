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

export interface ResizeModifiers {
  /** Hold Shift: lock aspect ratio anchored at opposite edge/corner */
  keepAspect?: boolean;
  /** Hold Ctrl: scale uniformly from center on all 4 sides (keeps aspect ratio) */
  fromCenter?: boolean;
}

export function computeResizedRect(
  orig: RegionRect,
  edge: ResizeEdge,
  nx: number,
  ny: number,
  minSize: number = MIN_REGION_SIZE,
  modifiers: ResizeModifiers = {}
): RegionRect {
  const { keepAspect = false, fromCenter = false } = modifiers;
  const origW = Math.max(minSize, orig.w);
  const origH = Math.max(minSize, orig.h);
  const origR = orig.x + origW;
  const origB = orig.y + origH;
  const minS = Math.max(minSize / origW, minSize / origH);

  // Ctrl: uniform scale on all 4 sides from center
  if (fromCenter) {
    const cx = orig.x + origW / 2;
    const cy = orig.y + origH / 2;
    const hw = origW / 2;
    const hh = origH / 2;
    const hasH = edge.includes("w") || edge.includes("e");
    const hasV = edge.includes("n") || edge.includes("s");
    const sx = Math.abs(nx - cx) / hw;
    const sy = Math.abs(ny - cy) / hh;
    const rawS = hasH && hasV ? Math.max(sx, sy) : hasH ? sx : sy;
    const maxS = Math.min(cx / hw, (1 - cx) / hw, cy / hh, (1 - cy) / hh);
    const s = Math.max(minS, Math.min(Math.max(minS, maxS), rawS));
    const w = origW * s;
    const h = origH * s;
    return { x: cx - w / 2, y: cy - h / 2, w, h };
  }

  // Shift: aspect-ratio-locked scale anchored at opposite edge/corner
  if (keepAspect) {
    const hasW = edge.includes("w");
    const hasE = edge.includes("e");
    const hasN = edge.includes("n");
    const hasS = edge.includes("s");
    const hasH = hasW || hasE;
    const hasV = hasN || hasS;

    let rawS = 1;
    if (hasH && hasV) {
      const dx = hasW ? Math.max(0, origR - nx) : Math.max(0, nx - orig.x);
      const dy = hasN ? Math.max(0, origB - ny) : Math.max(0, ny - orig.y);
      rawS = Math.max(dx / origW, dy / origH);
    } else if (hasH) {
      const dx = hasW ? Math.max(0, origR - nx) : Math.max(0, nx - orig.x);
      rawS = dx / origW;
    } else {
      const dy = hasN ? Math.max(0, origB - ny) : Math.max(0, ny - orig.y);
      rawS = dy / origH;
    }

    const cx = orig.x + origW / 2;
    const cy = orig.y + origH / 2;
    const maxSx = hasW ? origR / origW : hasE ? (1 - orig.x) / origW : Math.min(cx / (origW / 2), (1 - cx) / (origW / 2));
    const maxSy = hasN ? origB / origH : hasS ? (1 - orig.y) / origH : Math.min(cy / (origH / 2), (1 - cy) / (origH / 2));
    const maxS = Math.max(minS, Math.min(maxSx, maxSy));
    const s = Math.max(minS, Math.min(maxS, rawS));
    const w = origW * s;
    const h = origH * s;
    const x = hasW ? origR - w : hasE ? orig.x : cx - w / 2;
    const y = hasN ? origB - h : hasS ? orig.y : cy - h / 2;
    return { x, y, w, h };
  }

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
