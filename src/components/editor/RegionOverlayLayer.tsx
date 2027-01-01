import React, { useEffect, useRef } from "react";
import { Crop, X } from "lucide-react";
import type { CutoutRect, ZoomOverlay } from "../../types/ipc";
import type { RegionKind } from "../../hooks/useRegionDrag";
import type { RegionRect, ResizeEdge } from "../../utils/regionGeometry";

export type OverlayMode = "none" | "cutout" | "zoom";

interface RegionOverlayLayerProps {
  mode: OverlayMode;
  cutouts: CutoutRect[];
  zoomOverlays: ZoomOverlay[];
  croppingZoomIndex: number | null;
  draftRect: RegionRect | null;
  videoRef: React.RefObject<HTMLVideoElement | null>;
  videoReady: boolean;
  posterUrl: string | null;
  inBlank: boolean;
  playing: boolean;
  contentSize: { width: number; height: number } | null;
  onStartMove: (kind: RegionKind, index: number, orig: RegionRect, e: React.MouseEvent) => void;
  onStartResize: (
    kind: RegionKind,
    index: number,
    edge: ResizeEdge,
    orig: RegionRect,
    origSrc?: RegionRect,
    targetAspect?: number
  ) => void;
  onToggleCropZoom: (index: number) => void;
  onRemoveCutout: (index: number) => void;
  onRemoveZoom: (index: number) => void;
}

function isFullSideCutout(c: CutoutRect): boolean {
  const x1 = c.x + c.w;
  const y1 = c.y + c.h;
  const fullH = c.y <= 0.03 && y1 >= 0.97;
  const fullW = c.x <= 0.03 && x1 >= 0.97;
  return (
    (fullH && ((c.x <= 0.03 && x1 < 0.95) || (x1 >= 0.97 && c.x > 0.05))) ||
    (fullW && ((c.y <= 0.03 && y1 < 0.95) || (y1 >= 0.97 && c.y > 0.05)))
  );
}

function formatZoomBadge(z: ZoomOverlay): string {
  const sx = z.dst.w / Math.max(0.001, z.src.w);
  const sy = z.dst.h / Math.max(0.001, z.src.h);
  if (Math.abs(sx - sy) < 0.08) {
    return `${sx.toFixed(1)}×`;
  }
  return `${sx.toFixed(1)}×/${sy.toFixed(1)}×`;
}

function ResizeHandles({
  onStart,
}: {
  onStart: (edge: ResizeEdge) => (e: React.MouseEvent) => void;
}) {
  return (
    <>
      <div onMouseDown={onStart("n")} className="absolute -top-1.5 left-1.5 right-1.5 h-3 cursor-ns-resize" />
      <div onMouseDown={onStart("s")} className="absolute -bottom-1.5 left-1.5 right-1.5 h-3 cursor-ns-resize" />
      <div onMouseDown={onStart("w")} className="absolute -left-1.5 bottom-1.5 top-1.5 w-3 cursor-ew-resize" />
      <div onMouseDown={onStart("e")} className="absolute -right-1.5 bottom-1.5 top-1.5 w-3 cursor-ew-resize" />
      <div onMouseDown={onStart("nw")} className="absolute -left-2 -top-2 h-4 w-4 cursor-nwse-resize" />
      <div onMouseDown={onStart("ne")} className="absolute -right-2 -top-2 h-4 w-4 cursor-nesw-resize" />
      <div onMouseDown={onStart("sw")} className="absolute -bottom-2 -left-2 h-4 w-4 cursor-nesw-resize" />
      <div onMouseDown={onStart("se")} className="absolute -bottom-2 -right-2 h-4 w-4 cursor-nwse-resize" />
    </>
  );
}

export const RegionOverlayLayer: React.FC<RegionOverlayLayerProps> = ({
  mode,
  cutouts,
  zoomOverlays,
  croppingZoomIndex,
  draftRect,
  videoRef,
  videoReady,
  posterUrl,
  inBlank,
  playing,
  contentSize,
  onStartMove,
  onStartResize,
  onToggleCropZoom,
  onRemoveCutout,
  onRemoveZoom,
}) => {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const posterImgRef = useRef<{ url: string; img: HTMLImageElement } | null>(null);

  // Preload poster image once per URL and release it when cleared or when no zoom boxes exist
  useEffect(() => {
    if (!posterUrl || zoomOverlays.length === 0) {
      if (posterImgRef.current) {
        posterImgRef.current.img.src = "";
        posterImgRef.current = null;
      }
      return;
    }
    if (posterImgRef.current?.url === posterUrl) return;
    if (posterImgRef.current) {
      posterImgRef.current.img.src = "";
    }
    const img = new Image();
    img.src = posterUrl;
    posterImgRef.current = { url: posterUrl, img };
  }, [posterUrl, zoomOverlays.length]);

  const zoomOverlaysRef = useRef(zoomOverlays);
  zoomOverlaysRef.current = zoomOverlays;
  const drawFrameRef = useRef<(() => void) | null>(null);

  // Redraw immediately when zoom overlays move/resize without tearing down video listeners or rAF
  useEffect(() => {
    drawFrameRef.current?.();
  }, [zoomOverlays]);

  // Single lightweight canvas drawing all floating Zoom overlays directly from the main video frame
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const cssW = Math.max(1, contentSize?.width ?? canvas.clientWidth ?? 1);
    const cssH = Math.max(1, contentSize?.height ?? canvas.clientHeight ?? 1);
    const dpr = Math.min(2, window.devicePixelRatio || 1);
    const pxW = Math.max(1, Math.round(cssW * dpr));
    const pxH = Math.max(1, Math.round(cssH * dpr));
    if (canvas.width !== pxW || canvas.height !== pxH) {
      canvas.width = pxW;
      canvas.height = pxH;
    }

    const hasZooms = zoomOverlaysRef.current.length > 0;
    const drawFrame = () => {
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, cssW, cssH);
      const zooms = zoomOverlaysRef.current;
      if (inBlank || zooms.length === 0) return;

      const v = videoRef.current;
      let source: HTMLVideoElement | HTMLImageElement | null = null;
      let srcW = 0;
      let srcH = 0;

      if (v && videoReady && v.readyState >= 2 && v.videoWidth > 0 && v.videoHeight > 0) {
        source = v;
        srcW = v.videoWidth;
        srcH = v.videoHeight;
      } else if (
        posterImgRef.current &&
        posterImgRef.current.url === posterUrl &&
        posterImgRef.current.img.complete &&
        posterImgRef.current.img.naturalWidth > 0
      ) {
        source = posterImgRef.current.img;
        srcW = posterImgRef.current.img.naturalWidth;
        srcH = posterImgRef.current.img.naturalHeight;
      }

      if (!source || srcW <= 0 || srcH <= 0) return;
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = "high";

      for (const z of zooms) {
        const sx = z.src.x * srcW;
        const sy = z.src.y * srcH;
        const sw = Math.max(1, z.src.w * srcW);
        const sh = Math.max(1, z.src.h * srcH);
        const dx = z.dst.x * cssW;
        const dy = z.dst.y * cssH;
        const dw = Math.max(1, z.dst.w * cssW);
        const dh = Math.max(1, z.dst.h * cssH);
        ctx.drawImage(source, sx, sy, sw, sh, dx, dy, dw, dh);
      }
    };

    drawFrameRef.current = drawFrame;
    drawFrame();

    const v = videoRef.current as
      | (HTMLVideoElement & {
          requestVideoFrameCallback?: (cb: () => void) => number;
          cancelVideoFrameCallback?: (id: number) => void;
        })
      | null;
    const onVideoEvent = () => drawFrame();
    if (v) {
      v.addEventListener("seeked", onVideoEvent);
      v.addEventListener("loadeddata", onVideoEvent);
    }

    const posterEntry = posterImgRef.current;
    const onPosterLoad = () => drawFrame();
    if (posterEntry && !posterEntry.img.complete) {
      posterEntry.img.addEventListener("load", onPosterLoad);
    }

    let cancelled = false;
    let rafId = 0;
    let rvfcId: number | null = null;
    const scheduleNext = () => {
      if (cancelled) return;
      if (v && typeof v.requestVideoFrameCallback === "function") {
        rvfcId = v.requestVideoFrameCallback(tick);
      } else {
        rafId = window.requestAnimationFrame(tick);
      }
    };
    const tick = () => {
      if (cancelled) return;
      drawFrame();
      scheduleNext();
    };
    if (playing && videoReady && !inBlank && hasZooms) {
      scheduleNext();
    }

    return () => {
      cancelled = true;
      drawFrameRef.current = null;
      if (rafId) window.cancelAnimationFrame(rafId);
      if (rvfcId !== null && v && typeof v.cancelVideoFrameCallback === "function") {
        v.cancelVideoFrameCallback(rvfcId);
      }
      if (v) {
        v.removeEventListener("seeked", onVideoEvent);
        v.removeEventListener("loadeddata", onVideoEvent);
      }
      if (posterEntry) {
        posterEntry.img.removeEventListener("load", onPosterLoad);
      }
    };
  }, [zoomOverlays.length > 0, videoRef, videoReady, posterUrl, inBlank, playing, contentSize]);

  return (
    <>
      {/* Live Zoom Overlay Canvas (borderless, sits cleanly between video and cutout/handle layer) */}
      {zoomOverlays.length > 0 && (
        <canvas
          ref={canvasRef}
          className="pointer-events-none absolute inset-0 z-[15] h-full w-full"
        />
      )}

      {/* Interactive Zoom Handles (visible & draggable only in Zoom mode) */}
      {mode === "zoom" &&
        zoomOverlays.map((z, idx) => {
          const isCropping = croppingZoomIndex === idx;
          const srcAspect = z.src.w / Math.max(0.001, z.src.h);
          return (
            <div
              key={`zoom-${idx}`}
              onMouseDown={(e) => {
                if (e.button !== 0) return;
                e.stopPropagation();
                e.preventDefault();
                onStartMove("zoom", idx, z.dst, e);
              }}
              style={{
                left: `${z.dst.x * 100}%`,
                top: `${z.dst.y * 100}%`,
                width: `${z.dst.w * 100}%`,
                height: `${z.dst.h * 100}%`,
              }}
              title={
                isCropping
                  ? "Crop mode: drag edges/corners to trim (hold Shift to temporarily scale, click Crop or Esc to finish)"
                  : "Drag to move • Pull edge/corner to resize (Ctrl: uniform, Shift: ratio, Alt: reset stretch)"
              }
              className={`absolute z-20 cursor-move border-dashed hover:border-white ${
                isCropping
                  ? "border-2 border-amber-300"
                  : "border border-violet-300/90"
              }`}
            >
              <ResizeHandles
                onStart={(edge) => (e) => {
                  if (e.button !== 0) return;
                  e.stopPropagation();
                  e.preventDefault();
                  if (isCropping) {
                    onStartResize("zoom-crop", idx, edge, z.dst, z.src, srcAspect);
                  } else {
                    onStartResize("zoom", idx, edge, z.dst, undefined, srcAspect);
                  }
                }}
              />
              <div className="pointer-events-none absolute left-0 top-full z-10 mt-1 flex items-center gap-1 whitespace-nowrap">
                <span
                  className={`rounded-[2px] px-1 py-0.5 text-[11px] font-medium ${
                    isCropping
                      ? "bg-amber-500/95 font-semibold text-zinc-950"
                      : "bg-zinc-900/90 text-violet-200"
                  }`}
                >
                  {isCropping ? "Crop" : formatZoomBadge(z)}
                </span>
                <div className="pointer-events-auto flex items-center gap-1">
                  <button
                    onMouseDown={(e) => e.stopPropagation()}
                    onClick={(e) => {
                      e.stopPropagation();
                      onToggleCropZoom(idx);
                    }}
                    title={isCropping ? "Done cropping" : "Crop this zoom box"}
                    aria-label={isCropping ? "Done cropping" : "Crop this zoom box"}
                    className={`flex h-6 w-6 items-center justify-center rounded-[2px] transition ${
                      isCropping
                        ? "bg-amber-500 text-zinc-950 hover:bg-amber-400"
                        : "bg-zinc-800/90 text-zinc-200 hover:bg-violet-600 hover:text-white"
                    }`}
                  >
                    <Crop className="h-3 w-3" />
                  </button>
                  <button
                    onMouseDown={(e) => e.stopPropagation()}
                    onClick={(e) => {
                      e.stopPropagation();
                      onRemoveZoom(idx);
                    }}
                    title="Remove zoom"
                    aria-label="Remove zoom"
                    className="flex h-6 w-6 items-center justify-center rounded-[2px] bg-zinc-800/90 text-zinc-200 hover:bg-red-700 hover:text-white"
                  >
                    <X className="h-3 w-3" />
                  </button>
                </div>
              </div>
            </div>
          );
        })}

      {/* Live Cutout Overlays (black boxes + move/resize handles + auto-crop indicators) */}
      {cutouts.map((c, idx) => {
        const autoCrop = isFullSideCutout(c);
        return (
          <div
            key={`cutout-${idx}`}
            onMouseDown={(e) => {
              if (mode !== "cutout" || e.button !== 0) return;
              e.stopPropagation();
              e.preventDefault();
              onStartMove("cutout", idx, c, e);
            }}
            style={{
              left: `${c.x * 100}%`,
              top: `${c.y * 100}%`,
              width: `${c.w * 100}%`,
              height: `${c.h * 100}%`,
            }}
            className={`group/cutout absolute z-20 bg-black ${
              mode === "cutout"
                ? "cursor-move border border-dashed border-zinc-400/80 hover:border-white"
                : "pointer-events-none"
            }`}
          >
            {mode === "cutout" && (
              <>
                <ResizeHandles
                  onStart={(edge) => (e) => {
                    if (e.button !== 0) return;
                    e.stopPropagation();
                    e.preventDefault();
                    onStartResize("cutout", idx, edge, c);
                  }}
                />
                {autoCrop && (
                  <span className="pointer-events-none absolute left-1 top-1 rounded-[2px] bg-zinc-800/90 px-1 py-0.5 text-[11px] font-medium text-zinc-200">
                    Auto-Crop
                  </span>
                )}
                <button
                  onMouseDown={(e) => e.stopPropagation()}
                  onClick={(e) => {
                    e.stopPropagation();
                    onRemoveCutout(idx);
                  }}
                  title="Remove cutout"
                  aria-label="Remove cutout"
                  className="absolute right-1 top-1 z-10 flex h-6 w-6 items-center justify-center rounded-[2px] bg-zinc-800/90 text-zinc-200 hover:bg-red-700 hover:text-white"
                >
                  <X className="h-3 w-3" />
                </button>
              </>
            )}
          </div>
        );
      })}

      {/* Active Draw Draft Preview */}
      {draftRect && draftRect.w > 0 && draftRect.h > 0 && (
        <div
          style={{
            left: `${draftRect.x * 100}%`,
            top: `${draftRect.y * 100}%`,
            width: `${draftRect.w * 100}%`,
            height: `${draftRect.h * 100}%`,
          }}
          className={`pointer-events-none absolute z-30 border border-dashed ${
            mode === "zoom"
              ? "border-violet-300 bg-violet-500/15"
              : "border-white bg-black/75"
          }`}
        />
      )}
    </>
  );
};
