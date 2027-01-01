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

/** Where a freshly drawn zoom is shown: magnified up to 2.5x around the same spot, inside the frame. */
export function magnifiedRect(src: RegionRect): RegionRect {
  const k = Math.max(1, Math.min(2.5, 1 / Math.max(src.w, src.h)));
  const w = src.w * k;
  const h = src.h * k;
  const x = Math.max(0, Math.min(1 - w, src.x + src.w / 2 - w / 2));
  const y = Math.max(0, Math.min(1 - h, src.y + src.h / 2 - h / 2));
  return { x, y, w, h };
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
  /** Hold Alt: reset stretch to this exact width/height ratio and scale uniformly from center */
  targetAspect?: number;
}

export function computeResizedRect(
  orig: RegionRect,
  edge: ResizeEdge,
  nx: number,
  ny: number,
  minSize: number = MIN_REGION_SIZE,
  modifiers: ResizeModifiers = {}
): RegionRect {
  const { keepAspect = false, fromCenter = false, targetAspect } = modifiers;
  const origW = Math.max(minSize, orig.w);
  const origH = Math.max(minSize, orig.h);
  const origR = orig.x + origW;
  const origB = orig.y + origH;
  const minS = Math.max(minSize / origW, minSize / origH);

  // Alt: reset any prior stretching back to true source aspect ratio, centered uniformly
  if (targetAspect !== undefined && targetAspect > 0) {
    const cx = orig.x + origW / 2;
    const cy = orig.y + origH / 2;
    const hasH = edge.includes("w") || edge.includes("e");
    const hasV = edge.includes("n") || edge.includes("s");
    // Base un-stretched box keeping the same geometric area or width reference
    const baseH = Math.sqrt((origW * origH) / targetAspect);
    const baseW = baseH * targetAspect;
    const hw = Math.max(minSize / 2, baseW / 2);
    const hh = Math.max(minSize / 2, baseH / 2);
    const sx = Math.abs(nx - cx) / hw;
    const sy = Math.abs(ny - cy) / hh;
    const rawS = hasH && hasV ? Math.max(sx, sy) : hasH ? sx : sy;
    const minTs = Math.max(minSize / (hw * 2), minSize / (hh * 2));
    const maxS = Math.min(cx / hw, (1 - cx) / hw, cy / hh, (1 - cy) / hh);
    const s = Math.max(minTs, Math.min(Math.max(minTs, maxS), rawS));
    const w = hw * 2 * s;
    const h = hh * 2 * s;
    return { x: cx - w / 2, y: cy - h / 2, w, h };
  }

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

/**
 * In-place crop for a Zoom box: moving an edge/corner trims or reveals the exact
 * matching portion of `src` while keeping the zoomed pixels locked in place.
 */
export function computeCroppedZoom(
  origSrc: RegionRect,
  origDst: RegionRect,
  edge: ResizeEdge,
  nx: number,
  ny: number,
  minSize: number = MIN_REGION_SIZE
): { src: RegionRect; dst: RegionRect } {
  const minDstL = Math.max(0, origDst.x - (origSrc.x / Math.max(1e-6, origSrc.w)) * origDst.w);
  const maxDstR = Math.min(1, origDst.x + ((1 - origSrc.x) / Math.max(1e-6, origSrc.w)) * origDst.w);
  const minDstT = Math.max(0, origDst.y - (origSrc.y / Math.max(1e-6, origSrc.h)) * origDst.h);
  const maxDstB = Math.min(1, origDst.y + ((1 - origSrc.y) / Math.max(1e-6, origSrc.h)) * origDst.h);

  let left = origDst.x;
  let top = origDst.y;
  let right = origDst.x + origDst.w;
  let bottom = origDst.y + origDst.h;

  if (edge.includes("w")) left = Math.min(right - minSize, Math.max(minDstL, nx));
  if (edge.includes("e")) right = Math.max(left + minSize, Math.min(maxDstR, nx));
  if (edge.includes("n")) top = Math.min(bottom - minSize, Math.max(minDstT, ny));
  if (edge.includes("s")) bottom = Math.max(top + minSize, Math.min(maxDstB, ny));

  const dst: RegionRect = { x: left, y: top, w: right - left, h: bottom - top };
  const u0 = (dst.x - origDst.x) / Math.max(1e-6, origDst.w);
  const v0 = (dst.y - origDst.y) / Math.max(1e-6, origDst.h);
  const u1 = (dst.x + dst.w - origDst.x) / Math.max(1e-6, origDst.w);
  const v1 = (dst.y + dst.h - origDst.y) / Math.max(1e-6, origDst.h);

  const sx0 = Math.max(0, Math.min(1, origSrc.x + u0 * origSrc.w));
  const sy0 = Math.max(0, Math.min(1, origSrc.y + v0 * origSrc.h));
  const sx1 = Math.max(sx0 + 0.005, Math.min(1, origSrc.x + u1 * origSrc.w));
  const sy1 = Math.max(sy0 + 0.005, Math.min(1, origSrc.y + v1 * origSrc.h));

  return {
    src: { x: sx0, y: sy0, w: sx1 - sx0, h: sy1 - sy0 },
    dst,
  };
}
