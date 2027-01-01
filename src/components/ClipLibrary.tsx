import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  Check,
  Circle,
  Copy,
  FolderOpen,
  Radio,
  RefreshCw,
  Scissors,
  Search,
  Settings,
  Square,
  Trash2,
  TriangleAlert,
} from "lucide-react";
import {
  getClipPosterUrl,
  mediaUrl,
  type AppSettings,
  type CaptureStatus,
  type ClipInfo,
} from "../types/ipc";
import { formatClipLength } from "../utils/captureQuality";
import { cx, ui } from "../styles/ui";
import { prefetchClipAudioPreviews } from "../utils/audioPreviewCache";
import { Kbd } from "./ui/primitives";
import {
  formatDecimalMb,
  formatRelativeDate,
  formatShortDuration,
  matchesClipQuery,
} from "../utils/format";

export interface PreviewCacheEntry {
  timeSecs: number;
  frameDataUrl: string | null;
}

export interface PendingClip {
  id: string;
  label: string;
  startedAt: number;
}

interface ClipLibraryProps {
  clips: ClipInfo[];
  pendingClips: PendingClip[];
  loading: boolean;
  status: CaptureStatus | null;
  settings: AppSettings | null;
  hasCaptureBind: boolean;
  onRefresh: () => void | Promise<unknown>;
  onEditClip: (clip: ClipInfo, preview?: PreviewCacheEntry) => void;
  /** Resolves to whether the clip really reached the clipboard. */
  onCopyClip: (clip: ClipInfo) => Promise<boolean>;
  onDeleteClip: (clip: ClipInfo) => void;
  onDeletePendingClip: (pending: PendingClip) => void;
  onRevealClip: (clip: ClipInfo) => void;
  onToggleBuffer: () => void;
  onToggleManualRec: () => void;
  onOpenSettings: (field?: "clipHotkey" | null) => void;
}

/** Filter and scroll survive a visit to the editor, which unmounts this screen. */
const savedView = { query: "", scrollTop: 0 };

const MAX_SAVED_PREVIEW_CLIPS = 25;
const savedPreviewCache = new Map<string, PreviewCacheEntry>();

function rememberPreviewState(clipId: string, timeSecs: number, frameDataUrl?: string | null) {
  if (!Number.isFinite(timeSecs) || timeSecs < 0) return;
  const existing = savedPreviewCache.get(clipId);
  const nextFrame = frameDataUrl !== undefined ? frameDataUrl : (existing?.frameDataUrl ?? null);
  savedPreviewCache.delete(clipId);
  savedPreviewCache.set(clipId, { timeSecs, frameDataUrl: nextFrame });
  while (savedPreviewCache.size > MAX_SAVED_PREVIEW_CLIPS) {
    const oldest = savedPreviewCache.keys().next().value;
    if (oldest === undefined) break;
    savedPreviewCache.delete(oldest);
  }
}

function captureVideoFrameToDataUrl(
  video: HTMLVideoElement | null,
  maxWidth: number
): string | null {
  if (!video || video.readyState < 2 || video.videoWidth <= 0 || video.videoHeight <= 0) {
    return null;
  }
  try {
    const canvas = document.createElement("canvas");
    const targetW = Math.min(maxWidth, video.videoWidth);
    const targetH = Math.max(1, Math.round((targetW * video.videoHeight) / video.videoWidth));
    canvas.width = targetW;
    canvas.height = targetH;
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    ctx.imageSmoothingEnabled = true;
    ctx.imageSmoothingQuality = "high";
    ctx.drawImage(video, 0, 0, targetW, targetH);
    return canvas.toDataURL("image/jpeg", 0.92);
  } catch {
    return null;
  }
}

export const ClipLibrary: React.FC<ClipLibraryProps> = ({
  clips,
  pendingClips,
  loading,
  status,
  settings,
  hasCaptureBind,
  onRefresh,
  onEditClip,
  onCopyClip,
  onDeleteClip,
  onDeletePendingClip,
  onRevealClip,
  onToggleBuffer,
  onToggleManualRec,
  onOpenSettings,
}) => {
  const [query, setQuery] = useState(savedView.query);
  savedView.query = query;
  const scrollRef = useRef<HTMLElement | null>(null);
  useLayoutEffect(() => {
    if (scrollRef.current) scrollRef.current.scrollTop = savedView.scrollTop;
  }, []);
  const [hoveredId, setHoveredId] = useState<string | null>(null);
  const hoveredIdRef = useRef<string | null>(null);
  hoveredIdRef.current = hoveredId;
  const leftDuringScrubRef = useRef(false);
  const paintHoverFrameRef = useRef<(() => void) | null>(null);
  const [hoverVideoReady, setHoverVideoReady] = useState(false);
  // Painted straight to the DOM: it changes many times per second while previewing
  const hoverProgressRef = useRef(0);
  const progressFillRef = useRef<HTMLDivElement | null>(null);
  const progressKnobRef = useRef<HTMLDivElement | null>(null);
  const setHoverProgress = (ratio: number) => {
    hoverProgressRef.current = ratio;
    if (progressFillRef.current) progressFillRef.current.style.width = `${ratio * 100}%`;
    if (progressKnobRef.current) progressKnobRef.current.style.left = `${ratio * 100}%`;
  };
  useLayoutEffect(() => {
    setHoverProgress(hoverProgressRef.current);
  }, [hoveredId]);
  // Keeps "5m ago" labels moving while nothing else re-renders the grid
  const [minute, setMinute] = useState(0);
  useEffect(() => {
    const timer = window.setInterval(() => setMinute((n) => n + 1), 60_000);
    return () => window.clearInterval(timer);
  }, []);
  const [scrubbingClipId, setScrubbingClipId] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [cacheVersion, setCacheVersion] = useState(0);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const handleRefresh = async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await Promise.all([
        Promise.resolve(onRefresh()),
        new Promise<void>((resolve) => setTimeout(resolve, 450)),
      ]);
    } finally {
      if (mountedRef.current) setRefreshing(false);
    }
  };
  const hoverVideoRef = useRef<HTMLVideoElement | null>(null);
  const hoverCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const pendingInitialSeekRef = useRef(false);
  const scrubBarRef = useRef<HTMLDivElement | null>(null);
  const suppressNextClickRef = useRef(false);

  const filtered = useMemo(() => {
    return clips.filter((c) => matchesClipQuery(c.fileName, query));
  }, [clips, query]);

  const seekHoverVideo = (clipId: string, clientX: number, clipDuration: number) => {
    const bar = scrubBarRef.current;
    const video = hoverVideoRef.current;
    if (!bar) return;
    const rect = bar.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / Math.max(1, rect.width)));
    setHoverProgress(ratio);
    const dur =
      video && Number.isFinite(video.duration) && video.duration > 0 ? video.duration : clipDuration;
    if (dur > 0) {
      const targetTime = ratio * dur;
      rememberPreviewState(clipId, targetTime);
      if (video) {
        video.currentTime = targetTime;
      }
    }
  };

  const endHoverPreview = (clipId: string) => {
    const v = hoverVideoRef.current;
    if (v && Number.isFinite(v.currentTime)) {
      const frame = captureVideoFrameToDataUrl(v, 640);
      const existing = savedPreviewCache.get(clipId);
      rememberPreviewState(
        clipId,
        frame ? v.currentTime : (existing?.timeSecs ?? v.currentTime),
        frame ?? existing?.frameDataUrl ?? null
      );
      setCacheVersion((n) => n + 1);
    }
    pendingInitialSeekRef.current = false;
    setHoverVideoReady(false);
    setHoveredId((prev) => (prev === clipId ? null : prev));
  };

  // Stop hover preview rAF if the currently hovered clip disappears due to delete or filter
  useEffect(() => {
    if (hoveredId && !filtered.some((c) => c.id === hoveredId)) {
      pendingInitialSeekRef.current = false;
      setHoverVideoReady(false);
      setHoveredId(null);
    }
  }, [hoveredId, filtered]);

  useEffect(() => {
    if (!scrubbingClipId) return;
    const clip = clips.find((c) => c.id === scrubbingClipId);
    const dur = clip?.durationSecs ?? 0;
    let clickResetTimer: number | null = null;
    const onMove = (e: MouseEvent) => seekHoverVideo(scrubbingClipId, e.clientX, dur);
    const onUp = (e: Event) => {
      const shouldEndHover = e.type === "blur" || leftDuringScrubRef.current;
      leftDuringScrubRef.current = false;
      setScrubbingClipId(null);
      if (shouldEndHover) {
        endHoverPreview(scrubbingClipId);
      } else if (hoverVideoRef.current && hoveredIdRef.current === scrubbingClipId) {
        hoverVideoRef.current.play().catch(() => {});
      }
      if (clickResetTimer !== null) window.clearTimeout(clickResetTimer);
      clickResetTimer = window.setTimeout(() => {
        suppressNextClickRef.current = false;
      }, 0);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    window.addEventListener("blur", onUp);
    return () => {
      if (clickResetTimer !== null) window.clearTimeout(clickResetTimer);
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      window.removeEventListener("blur", onUp);
    };
  }, [scrubbingClipId, clips]);

  // Render hovered video through a high-quality downscaled canvas (Skia bicubic/Mitchell)
  // so small grid previews stay crisp instead of WebView2's blurry bilinear video overlay,
  // and keep the thumbnail visible until the very first real frame is painted (zero black flash).
  useEffect(() => {
    if (!hoveredId) {
      setHoverVideoReady(false);
      return;
    }
    let cancelled = false;
    let rafId: number | null = null;
    let rvfcId: number | null = null;

    let paintedOnce = false;
    let rvfcVideo:
      | (HTMLVideoElement & { cancelVideoFrameCallback?: (id: number) => void })
      | null = null;

    const drawCurrentFrame = () => {
      if (cancelled) return;
      const video = hoverVideoRef.current;
      const canvas = hoverCanvasRef.current;
      if (
        video &&
        canvas &&
        video.readyState >= 2 &&
        video.videoWidth > 0 &&
        video.videoHeight > 0 &&
        !pendingInitialSeekRef.current
      ) {
        const dpr = Math.min(2, window.devicePixelRatio || 1);
        const cssW = canvas.clientWidth || 400;
        const cssH = canvas.clientHeight || 225;
        const targetW = Math.max(1, Math.round(cssW * dpr));
        const targetH = Math.max(1, Math.round(cssH * dpr));
        if (canvas.width !== targetW || canvas.height !== targetH) {
          canvas.width = targetW;
          canvas.height = targetH;
        }
        const ctx = canvas.getContext("2d", { alpha: false });
        if (ctx) {
          ctx.imageSmoothingEnabled = true;
          ctx.imageSmoothingQuality = "high";
          // object-cover crop calculation
          const srcRatio = video.videoWidth / video.videoHeight;
          const dstRatio = targetW / targetH;
          let sx = 0;
          let sy = 0;
          let sw = video.videoWidth;
          let sh = video.videoHeight;
          if (srcRatio > dstRatio) {
            sw = video.videoHeight * dstRatio;
            sx = (video.videoWidth - sw) / 2;
          } else if (srcRatio < dstRatio) {
            sh = video.videoWidth / dstRatio;
            sy = (video.videoHeight - sh) / 2;
          }
          ctx.drawImage(video, sx, sy, sw, sh, 0, 0, targetW, targetH);
          if (!paintedOnce) {
            paintedOnce = true;
            setHoverVideoReady(true);
          }
        }
      }
    };

    paintHoverFrameRef.current = drawCurrentFrame;

    const paintFrame = () => {
      drawCurrentFrame();
      scheduleNext();
    };

    const scheduleNext = () => {
      if (cancelled) return;
      const video = hoverVideoRef.current as
        | (HTMLVideoElement & {
            requestVideoFrameCallback?: (cb: () => void) => number;
            cancelVideoFrameCallback?: (id: number) => void;
          })
        | null;
      if (paintedOnce && video && typeof video.requestVideoFrameCallback === "function") {
        rvfcVideo = video;
        rvfcId = video.requestVideoFrameCallback(paintFrame);
      } else {
        rafId = window.requestAnimationFrame(paintFrame);
      }
    };

    const onWindowInactive = () => {
      if (hoveredIdRef.current) {
        endHoverPreview(hoveredIdRef.current);
      }
    };
    const onVisibilityChange = () => {
      if (document.hidden) onWindowInactive();
    };
    window.addEventListener("blur", onWindowInactive);
    document.addEventListener("visibilitychange", onVisibilityChange);

    rafId = window.requestAnimationFrame(paintFrame);

    return () => {
      cancelled = true;
      paintHoverFrameRef.current = null;
      window.removeEventListener("blur", onWindowInactive);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      if (rafId !== null) window.cancelAnimationFrame(rafId);
      if (rvfcId !== null && rvfcVideo && typeof rvfcVideo.cancelVideoFrameCallback === "function") {
        rvfcVideo.cancelVideoFrameCallback(rvfcId);
      }
    };
  }, [hoveredId]);

  const handleCopy = async (clip: ClipInfo) => {
    if (!(await onCopyClip(clip)) || !mountedRef.current) return;
    setCopiedId(clip.id);
    setTimeout(() => setCopiedId((prev) => (prev === clip.id ? null : prev)), 1500);
  };

  const handleOpenEditor = (clip: ClipInfo) => {
    if (hoveredId === clip.id && hoverVideoRef.current) {
      const frame = captureVideoFrameToDataUrl(hoverVideoRef.current, 1280);
      const t = hoverVideoRef.current.currentTime;
      rememberPreviewState(clip.id, Number.isFinite(t) ? t : 0, frame);
    }
    onEditClip(clip, savedPreviewCache.get(clip.id));
  };

  const isBuffering = status?.state === "buffering" || status?.state === "recording";
  const isRecording = status?.state === "recording";
  const captureWarning = !isBuffering
    ? null
    : status?.noVideoSignal
      ? "No image from your monitor. Clips saved now will be black. Check that it is connected, on and unlocked."
      : (status?.lastError ?? null);
  const captureState:
    | "loading"
    | "unbound"
    | "idle"
    | "recording"
    | "warning"
    | "waiting"
    | "on" = !settings
    ? "loading"
    : isRecording
      ? "recording"
      : !hasCaptureBind
        ? "unbound"
        : !isBuffering
          ? "idle"
          : captureWarning
            ? "warning"
            : status?.waitingForGame
              ? "waiting"
              : "on";
  const filtering = query.trim() !== "";
  const clipLength = formatClipLength(settings?.replayBufferSecs ?? 0);

  // The status poll re-renders this screen every second while buffering; the grid only has to
  // follow its own inputs. The callbacks from App only touch refs and state setters.
  const clipCards = useMemo(
    () =>
      filtered.map((clip) => {
        const isHovered = hoveredId === clip.id;
        const cached = savedPreviewCache.get(clip.id);
        const displayThumb = getClipPosterUrl(clip, cached?.frameDataUrl);

        return (
          <div key={clip.id} className={cx("group flex flex-col overflow-hidden", ui.card.clip)}>
            {/* Thumbnail / Hover Auto-Play Preview with Grabbable Progress Bar */}
            <div
              onMouseEnter={() => {
                prefetchClipAudioPreviews(clip);
                const saved = savedPreviewCache.get(clip.id)?.timeSecs ?? 0;
                const initialRatio =
                  clip.durationSecs > 0
                    ? Math.max(0, Math.min(1, saved / clip.durationSecs))
                    : 0;
                leftDuringScrubRef.current = false;
                pendingInitialSeekRef.current = saved > 0.05;
                setHoverVideoReady(false);
                setHoveredId(clip.id);
                setHoverProgress(initialRatio);
              }}
              onMouseLeave={() => {
                if (scrubbingClipId === clip.id) {
                  leftDuringScrubRef.current = true;
                } else {
                  endHoverPreview(clip.id);
                }
              }}
              onClick={() => {
                if (suppressNextClickRef.current) {
                  suppressNextClickRef.current = false;
                  return;
                }
                handleOpenEditor(clip);
              }}
              className="relative aspect-video w-full cursor-pointer overflow-hidden bg-black"
            >
              {displayThumb && (
                <img
                  src={displayThumb}
                  alt={clip.fileName}
                  loading="lazy"
                  className="h-full w-full object-cover"
                />
              )}

              {isHovered && (
                <>
                  <canvas
                    ref={hoverCanvasRef}
                    className={`pointer-events-none absolute inset-0 h-full w-full transition-opacity duration-100 ${
                      hoverVideoReady ? "opacity-100" : "opacity-0"
                    }`}
                  />
                  <video
                    ref={hoverVideoRef}
                    src={mediaUrl(clip.path, clip.id)}
                    crossOrigin="anonymous"
                    autoPlay
                    loop
                    playsInline
                    onLoadedMetadata={(e) => {
                      const v = e.currentTarget;
                      v.muted = false;
                      v.volume = 1;
                      v.play().catch(() => {
                        // Fallback to muted autoplay if WebView2 requires a prior user gesture
                        v.muted = true;
                        v.play().catch(() => {});
                      });
                      const saved = savedPreviewCache.get(clip.id)?.timeSecs;
                      const dur =
                        Number.isFinite(v.duration) && v.duration > 0
                          ? v.duration
                          : clip.durationSecs;
                      if (saved && saved > 0.05 && dur > 0) {
                        const clamped = Math.min(saved, Math.max(0, dur - 0.05));
                        v.currentTime = clamped;
                        setHoverProgress(Math.max(0, Math.min(1, clamped / dur)));
                      } else {
                        pendingInitialSeekRef.current = false;
                      }
                    }}
                    onSeeked={() => {
                      pendingInitialSeekRef.current = false;
                      paintHoverFrameRef.current?.();
                    }}
                    onTimeUpdate={(e) => {
                      if (scrubbingClipId === clip.id) return;
                      const v = e.currentTarget;
                      const dur =
                        Number.isFinite(v.duration) && v.duration > 0
                          ? v.duration
                          : clip.durationSecs;
                      if (dur > 0) {
                        rememberPreviewState(clip.id, v.currentTime);
                        setHoverProgress(Math.max(0, Math.min(1, v.currentTime / dur)));
                      }
                    }}
                    className="pointer-events-none absolute h-px w-px opacity-0"
                  />
                </>
              )}

              {/* Duration & Resolution Badges */}
              <div className={cx(ui.badge.overlay, "absolute bottom-4 right-2 text-[11px] text-zinc-100")}>
                {formatShortDuration(clip.durationSecs)}
              </div>
              <div className={cx(ui.badge.overlay, "absolute left-2 top-2 text-[11px] text-zinc-300")}>
                {clip.height}p{Math.round(clip.fps)}
              </div>

              {/* Grabbable Playback Progress Bar */}
              {isHovered && (
                <div
                  ref={scrubBarRef}
                  onClick={(e) => e.stopPropagation()}
                  onMouseDown={(e) => {
                    if (e.button !== 0) return;
                    e.preventDefault();
                    e.stopPropagation();
                    suppressNextClickRef.current = true;
                    leftDuringScrubRef.current = false;
                    if (hoverVideoRef.current && !hoverVideoRef.current.paused) {
                      hoverVideoRef.current.pause();
                    }
                    setScrubbingClipId(clip.id);
                    seekHoverVideo(clip.id, e.clientX, clip.durationSecs);
                  }}
                  title="Scrub"
                  className="group/scrub absolute inset-x-0 bottom-0 z-10 flex h-5 cursor-ew-resize items-end bg-gradient-to-t from-black/75 to-transparent px-0 pb-0"
                >
                  <div className="relative h-1.5 w-full bg-zinc-700/80 transition-all group-hover/scrub:h-2">
                    <div ref={progressFillRef} className="h-full bg-zinc-200" />
                    <div
                      ref={progressKnobRef}
                      className="absolute top-1/2 h-3 w-3 -translate-x-1/2 -translate-y-1/2 rounded-chip bg-white shadow ring-1 ring-zinc-900"
                    />
                  </div>
                </div>
              )}
            </div>

            {/* Card Info & 1-Click Actions */}
            <div className="flex flex-col gap-2 p-3">
              <div className="flex items-start justify-between gap-2">
                <div className="min-w-0">
                  <p
                    className="truncate text-xs font-medium text-zinc-100"
                    title={clip.fileName}
                  >
                    {clip.fileName}
                  </p>
                  <p className="mt-0.5 text-[11px] text-zinc-400">
                    {formatRelativeDate(clip.createdMs)} • {formatDecimalMb(clip.sizeBytes)}
                    {clip.audioTracks.length > 1 ? ` • ${clip.audioTracks.length} audio tracks` : ""}
                  </p>
                </div>
              </div>

              <div className="flex items-center gap-1.5 pt-0.5">
                <button
                  onClick={() => {
                    if (suppressNextClickRef.current) {
                      suppressNextClickRef.current = false;
                      return;
                    }
                    handleOpenEditor(clip);
                  }}
                  className={cx(
                    ui.button.primary,
                    "flex flex-1 items-center justify-center gap-1.5 py-1.5 text-xs font-medium"
                  )}
                >
                  <Scissors className="h-3.5 w-3.5" />
                  Quick Edit
                </button>

                <button
                  onClick={() => handleCopy(clip)}
                  className={ui.button.icon}
                  title={copiedId === clip.id ? "Copied" : "Copy"}
                  aria-label={copiedId === clip.id ? "Copied" : `Copy ${clip.fileName}`}
                >
                  {copiedId === clip.id ? (
                    <Check className="h-3.5 w-3.5 text-emerald-400" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                </button>

                <button
                  onClick={() => onRevealClip(clip)}
                  className={ui.button.icon}
                  title="Folder Location"
                  aria-label={`Show ${clip.fileName} in folder`}
                >
                  <FolderOpen className="h-3.5 w-3.5" />
                </button>

                <button
                  onClick={() => onDeleteClip(clip)}
                  className={ui.button.iconDanger}
                  title="Move to Recycle Bin (Ctrl+Z to undo)"
                  aria-label={`Move ${clip.fileName} to Recycle Bin`}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </button>
              </div>
            </div>
          </div>
        );
      }),
    [filtered, hoveredId, hoverVideoReady, scrubbingClipId, copiedId, cacheVersion, minute]
  );

  return (
    <div className="flex h-full flex-col bg-zinc-950 text-zinc-100">
      {/* Top Action & Capture Status Bar */}
      <header className="flex items-center justify-between gap-3 border-b border-zinc-800 bg-zinc-900/90 px-5 py-2.5">
        <div className="flex items-center gap-3">
          <div>
            <h1 className="text-sm font-semibold tracking-tight text-zinc-100">QuickClipping</h1>
            <div className="flex items-center gap-2 text-xs tabular-nums text-zinc-400">
              <span className="flex items-center gap-1.5">
                <span
                  className={cx(
                    "h-2 w-2 rounded-chip",
                    {
                      loading: "bg-zinc-600",
                      unbound: "bg-red-500",
                      idle: "bg-amber-400",
                      recording: "animate-pulse bg-red-500",
                      warning: "bg-amber-400",
                      waiting: "bg-sky-400",
                      on: "bg-emerald-500",
                    }[captureState]
                  )}
                />
                {
                  {
                    loading: "Starting...",
                    unbound: "Not recording: no hotkey set",
                    idle: "Buffer off: Save Clip won't work",
                    recording: `Recording ${formatShortDuration(status?.manualRecordingSecs ?? 0)}`,
                    warning: status?.noVideoSignal
                      ? "Buffering, no image"
                      : "Buffering with a problem",
                    waiting: "Ready: waiting for a game",
                    on: `Buffering last ${formatClipLength(Math.round(status?.bufferedSecs ?? 0))} (${(
                      status?.bufferedMb ?? 0
                    ).toFixed(0)} MB)`,
                  }[captureState]
                }
              </span>
            </div>
          </div>
        </div>

        <div className="flex items-start gap-2">
          <button
            onClick={onToggleManualRec}
            className={cx(
              "flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium",
              isRecording ? ui.button.danger : ui.button.secondary
            )}
            title={
              settings?.manualRecordHotkey
                ? `Toggle Recording (${settings.manualRecordHotkey})`
                : "Toggle Recording"
            }
          >
            {isRecording ? (
              <Square className="h-3.5 w-3.5" />
            ) : (
              <Circle className="h-3.5 w-3.5 text-red-400" />
            )}
            {isRecording ? "Stop Recording" : "Record"}
          </button>

          <button
            onClick={onToggleBuffer}
            disabled={!settings}
            className={cx(
              "flex items-center gap-1.5 rounded-control px-2.5 py-1.5 text-xs font-medium transition",
              !hasCaptureBind || !isBuffering
                ? "bg-zinc-800 text-zinc-200 hover:bg-zinc-700"
                : captureWarning
                  ? "bg-amber-950/70 text-amber-200 hover:bg-amber-900/60"
                  : "bg-emerald-950/70 text-emerald-300 hover:bg-emerald-900/60"
            )}
            title={
              hasCaptureBind
                ? "Start or stop the replay buffer"
                : "Set a hotkey to enable the replay buffer"
            }
          >
            <Radio className="h-3.5 w-3.5" />
            {settings && !hasCaptureBind
              ? "Set Hotkey"
              : isBuffering
                ? "Stop Buffer"
                : "Start Buffer"}
          </button>

          <button
            onClick={() => onOpenSettings()}
            className={ui.button.icon}
            title="Settings"
            aria-label="Settings"
          >
            <Settings className="h-4 w-4" />
          </button>
        </div>
      </header>

      {captureWarning && (
        <div role="alert" className={ui.banner.warning}>
          <TriangleAlert className="h-3.5 w-3.5 shrink-0" />
          <span className="min-w-0 flex-1">{captureWarning}</span>
        </div>
      )}

      {/* Search & Folder Toolbar */}
      <div className="flex items-center justify-between gap-3 px-5 py-3">
        <div className="relative max-w-sm flex-1">
          <Search className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-zinc-400" />
          <input
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Filter clips... (e.g. 18 12 or 1812)"
            aria-label="Filter clips"
            className={cx(ui.input.search, "w-full py-1.5 pl-8 pr-3 text-xs")}
          />
        </div>

        <div className="flex items-center gap-3 text-xs text-zinc-400">
          <span className="truncate max-w-xs" title={settings?.clipFolder}>
            {settings?.clipFolder ?? ""}
          </span>
          <span>
            • {filtered.length} {filtered.length === 1 ? "clip" : "clips"}
          </span>
          <button
            onClick={handleRefresh}
            disabled={refreshing || loading}
            className={cx(ui.button.subtle, "flex items-center gap-1 px-2 py-1")}
          >
            <RefreshCw className={`h-3 w-3 ${refreshing || loading ? "animate-spin" : ""}`} />
            {refreshing || loading ? "Refreshing..." : "Refresh"}
          </button>
        </div>
      </div>

      {/* Fast Clip Grid (Single Active Hover Video Element + 25-Clip RAM Frame/Time Cache) */}
      <main
        ref={scrollRef}
        onScroll={(e) => {
          savedView.scrollTop = e.currentTarget.scrollTop;
        }}
        className="flex-1 overflow-y-auto px-5 pb-6"
      >
        {filtered.length === 0 && pendingClips.length === 0 ? (
          <div className="flex h-64 flex-col items-center justify-center rounded-panel border border-dashed border-zinc-800 bg-zinc-900/40 text-center">
            <Scissors className="h-8 w-8 text-zinc-600" />
            <p className="mt-3 text-sm font-medium text-zinc-300">
              {filtering
                ? "No clips match your filter"
                : !settings || (loading && clips.length === 0)
                  ? "Loading clips..."
                  : settings.clipHotkey
                    ? "No clips yet"
                    : "Set a hotkey to start clipping"}
            </p>
            {filtering ? (
              <p className="mt-1 text-xs text-zinc-400">Try another name or clear the filter.</p>
            ) : !settings || (loading && clips.length === 0) ? null : settings.clipHotkey ? (
              <p className="mt-1 text-xs text-zinc-400">
                {isBuffering ? "Press " : "Start the buffer, then press "}
                <Kbd>{settings.clipHotkey}</Kbd> to save your last {clipLength}.
              </p>
            ) : (
              <>
                <p className="mt-1 text-xs text-zinc-400">
                  QuickClipping keeps the last {clipLength} in RAM. Your hotkey saves it.
                </p>
                <button
                  onClick={() => onOpenSettings("clipHotkey")}
                  className={cx(ui.button.primary, "mt-3 px-3 py-1.5 text-xs font-medium")}
                >
                  Set Save Clip Hotkey
                </button>
              </>
            )}
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
            {pendingClips.map((pending) => (
              <div key={pending.id} className={cx("flex flex-col overflow-hidden", ui.card.pendingClip)}>
                <div className="relative flex aspect-video w-full flex-col items-center justify-center gap-2 overflow-hidden bg-zinc-950">
                  <div className="absolute inset-0 animate-pulse bg-gradient-to-br from-zinc-900/80 via-zinc-800/30 to-zinc-900/80" />
                  <div className="relative z-10 flex items-center gap-2 rounded-control border border-zinc-700/80 bg-zinc-900/90 px-2.5 py-1 text-xs font-medium text-zinc-200">
                    <RefreshCw className="h-3.5 w-3.5 animate-spin text-zinc-300" />
                    {pending.label}
                  </div>
                </div>
                <div className="flex flex-col gap-2 p-3">
                  <div className="min-w-0">
                    <p className="truncate text-xs font-medium text-zinc-300">
                      Preparing clip...
                    </p>
                    <p className="mt-0.5 text-[11px] text-zinc-400">
                      Reserving slot • loading preview
                    </p>
                  </div>
                  <div className="flex items-center gap-1.5 pt-0.5">
                    <div className="flex flex-1 items-center justify-center gap-1.5 rounded-control border border-zinc-700 bg-zinc-800 py-1.5 text-xs font-medium text-zinc-400 opacity-40">
                      <Scissors className="h-3.5 w-3.5" />
                      Quick Edit
                    </div>

                    <button
                      disabled
                      className={cx(ui.button.icon, "cursor-not-allowed opacity-30")}
                      title="Copy"
                    >
                      <Copy className="h-3.5 w-3.5" />
                    </button>

                    <button
                      disabled
                      className={cx(ui.button.icon, "cursor-not-allowed opacity-30")}
                      title="Folder Location"
                    >
                      <FolderOpen className="h-3.5 w-3.5" />
                    </button>

                    <button
                      onClick={() => onDeletePendingClip(pending)}
                      className={ui.button.iconDanger}
                      title="Delete when saved (Move to Recycle Bin)"
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                    </button>
                  </div>
                </div>
              </div>
            ))}
            {clipCards}
          </div>
        )}
      </main>
    </div>
  );
};
