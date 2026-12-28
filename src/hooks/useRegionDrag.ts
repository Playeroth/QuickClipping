import { useCallback, useEffect, useRef, useState } from "react";
import {
  computeCroppedZoom,
  computeMovedRect,
  computeResizedRect,
  MIN_REGION_SIZE,
  snapEdge,
  type RegionRect,
  type ResizeEdge,
} from "../utils/regionGeometry";

export type RegionKind = "cutout" | "zoom" | "zoom-crop";

export type RegionDragState =
  | { kind: RegionKind; op: "draw"; startX: number; startY: number }
  | {
      kind: RegionKind;
      op: "move";
      index: number;
      startX: number;
      startY: number;
      orig: RegionRect;
    }
  | {
      kind: RegionKind;
      op: "resize";
      index: number;
      edge: ResizeEdge;
      orig: RegionRect;
      origSrc?: RegionRect;
      targetAspect?: number;
    }
  | null;

interface ContentRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

interface UseRegionDragOptions {
  getContentRect: () => ContentRect | null;
  onCommitDraw: (kind: RegionKind, rect: RegionRect) => void;
  onUpdateRect: (kind: RegionKind, index: number, rect: RegionRect) => void;
  onUpdateZoomCrop?: (index: number, src: RegionRect, dst: RegionRect) => void;
}

/**
 * Shared window-level pointer drag controller for drawing, moving, resizing,
 * and in-place cropping of normalized (0..1) overlay regions (Cutout and Zoom).
 */
export function useRegionDrag({
  getContentRect,
  onCommitDraw,
  onUpdateRect,
  onUpdateZoomCrop,
}: UseRegionDragOptions) {
  const [drag, setDrag] = useState<RegionDragState>(null);
  const [draftRect, setDraftRect] = useState<RegionRect | null>(null);

  const callbacksRef = useRef({
    getContentRect,
    onCommitDraw,
    onUpdateRect,
    onUpdateZoomCrop,
  });
  callbacksRef.current = {
    getContentRect,
    onCommitDraw,
    onUpdateRect,
    onUpdateZoomCrop,
  };

  const startDraw = useCallback((kind: RegionKind, clientX: number, clientY: number) => {
    const vr = callbacksRef.current.getContentRect();
    if (!vr) return;
    const nx = snapEdge(Math.max(0, Math.min(1, (clientX - vr.left) / vr.width)));
    const ny = snapEdge(Math.max(0, Math.min(1, (clientY - vr.top) / vr.height)));
    setDrag({ kind, op: "draw", startX: nx, startY: ny });
    setDraftRect({ x: nx, y: ny, w: 0, h: 0 });
  }, []);

  const startMove = useCallback(
    (kind: RegionKind, index: number, orig: RegionRect, clientX: number, clientY: number) => {
      const vr = callbacksRef.current.getContentRect();
      if (!vr) return;
      setDrag({
        kind,
        op: "move",
        index,
        startX: (clientX - vr.left) / vr.width,
        startY: (clientY - vr.top) / vr.height,
        orig: { ...orig },
      });
    },
    []
  );

  const startResize = useCallback(
    (
      kind: RegionKind,
      index: number,
      edge: ResizeEdge,
      orig: RegionRect,
      origSrc?: RegionRect,
      targetAspect?: number
    ) => {
      setDrag({
        kind,
        op: "resize",
        index,
        edge,
        orig: { ...orig },
        origSrc: origSrc ? { ...origSrc } : undefined,
        targetAspect,
      });
    },
    []
  );

  const cancelDrag = useCallback(() => {
    if (drag && drag.op !== "draw") {
      if (drag.op === "resize" && drag.kind === "zoom-crop" && drag.origSrc) {
        callbacksRef.current.onUpdateZoomCrop?.(drag.index, drag.origSrc, drag.orig);
      } else {
        callbacksRef.current.onUpdateRect(drag.kind, drag.index, drag.orig);
      }
    }
    setDraftRect(null);
    setDrag(null);
  }, [drag]);

  useEffect(() => {
    if (!drag) return;
    let latest: RegionRect | null = null;

    const onMove = (e: MouseEvent) => {
      const vr = callbacksRef.current.getContentRect();
      if (!vr) return;
      const nx = snapEdge(Math.max(0, Math.min(1, (e.clientX - vr.left) / vr.width)));
      const ny = snapEdge(Math.max(0, Math.min(1, (e.clientY - vr.top) / vr.height)));

      if (drag.op === "draw") {
        latest = {
          x: Math.min(drag.startX, nx),
          y: Math.min(drag.startY, ny),
          w: Math.abs(nx - drag.startX),
          h: Math.abs(ny - drag.startY),
        };
        setDraftRect(latest);
      } else if (drag.op === "move") {
        const rawX = (e.clientX - vr.left) / vr.width;
        const rawY = (e.clientY - vr.top) / vr.height;
        const moved = computeMovedRect(drag.orig, rawX - drag.startX, rawY - drag.startY);
        callbacksRef.current.onUpdateRect(drag.kind, drag.index, moved);
      } else if (drag.kind === "zoom-crop" && drag.origSrc) {
        if (!e.shiftKey) {
          const cropped = computeCroppedZoom(
            drag.origSrc,
            drag.orig,
            drag.edge,
            nx,
            ny,
            MIN_REGION_SIZE
          );
          callbacksRef.current.onUpdateZoomCrop?.(drag.index, cropped.src, cropped.dst);
        } else {
          // Shift temporarily scales the zoom box while keeping its original src region intact.
          const resized = computeResizedRect(drag.orig, drag.edge, nx, ny, MIN_REGION_SIZE, {
            keepAspect: false,
            fromCenter: e.ctrlKey,
            targetAspect: e.altKey ? drag.targetAspect : undefined,
          });
          callbacksRef.current.onUpdateZoomCrop?.(drag.index, drag.origSrc, resized);
        }
      } else {
        const resized = computeResizedRect(drag.orig, drag.edge, nx, ny, MIN_REGION_SIZE, {
          keepAspect: e.shiftKey,
          fromCenter: e.ctrlKey,
          targetAspect: e.altKey ? drag.targetAspect : undefined,
        });
        callbacksRef.current.onUpdateRect(drag.kind, drag.index, resized);
      }
    };

    const onUp = () => {
      if (
        drag.op === "draw" &&
        latest &&
        latest.w >= MIN_REGION_SIZE &&
        latest.h >= MIN_REGION_SIZE
      ) {
        callbacksRef.current.onCommitDraw(drag.kind, latest);
      }
      setDraftRect(null);
      setDrag(null);
    };

    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    window.addEventListener("blur", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      window.removeEventListener("blur", onUp);
    };
  }, [drag]);

  return {
    drag,
    draftRect,
    startDraw,
    startMove,
    startResize,
    cancelDrag,
  };
}
