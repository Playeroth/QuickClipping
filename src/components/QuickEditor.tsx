import React, { useEffect, useMemo, useReducer, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  ArrowLeft,
  Check,
  Copy,
  Eraser,
  FolderOpen,
  PanelRightClose,
  PanelRightOpen,
  Pause,
  Play,
  Scissors,
  Trash2,
  Undo2,
  Volume2,
  VolumeX,
  X,
} from "lucide-react";
import {
  api,
  getClipPosterUrl,
  mediaUrl,
  type AudioTrackMix,
  type ClipInfo,
  type CompressionPlan,
  type ExportRequest,
  type ExportResult,
} from "../types/ipc";
import {
  buildRippleLayout,
  createInitialEditorState,
  editorReducer,
  getTrimBounds,
  sourceToVisualTime,
  visualToSourceTime,
} from "../state/editorReducer";
import { useBackHotkey } from "../hooks/useBackHotkey";
import { useMultiTrackPlayer } from "../hooks/useMultiTrackPlayer";
import {
  evaluateMathExpression,
  formatDecimalMb,
  formatReadableDuration,
  formatShortDuration,
  formatTime,
} from "../utils/format";
import { readStoredBoolean, readStoredNumber, writeStoredValue } from "../utils/storage";
import { cx, ui } from "../styles/ui";
import { Kbd, SectionCard } from "./ui/primitives";

interface QuickEditorProps {
  clip: ClipInfo;
  backHotkey?: string;
  initialPoster?: string | null;
  initialTime?: number;
  initialExportResult?: ExportResult | null;
  onBack: () => void;
  onExportComplete: (result: ExportResult) => void;
}

const TOOLS_WIDTH_KEY = "quickclipping.configPanelWidth";
const TOOLS_COLLAPSED_KEY = "quickclipping.configPanelCollapsed";
const EDITOR_VOLUME_KEY = "quickclipping.editorPreviewVolumeV2";
const DEFAULT_TOOLS_WIDTH = 320;
const MIN_TOOLS_WIDTH = 240;
const MAX_TOOLS_WIDTH = 520;


export const QuickEditor: React.FC<QuickEditorProps> = ({
  clip,
  backHotkey = "Shift",
  initialPoster = null,
  initialTime = 0,
  initialExportResult = null,
  onBack,
  onExportComplete,
}) => {
  const [state, dispatch] = useReducer(
    editorReducer,
    Math.max(0.5, clip.durationSecs),
    createInitialEditorState
  );

  const [audioTracks, setAudioTracks] = useState<AudioTrackMix[]>(() =>
    clip.audioTracks.map((t) => ({
      trackIndex: t.trackIndex,
      label: t.label,
      muted: false,
      volume: 1.0,
    }))
  );
  const [soloIndices, setSoloIndices] = useState<number[]>([]);
  const [audioPreviewPaths, setAudioPreviewPaths] = useState<string[]>([]);
  const [filmstripPath, setFilmstripPath] = useState<string | null>(null);
  const [videoReady, setVideoReady] = useState(false);

  const [sizeMbValue, setSizeMbValue] = useState<number>(0);
  const [sizeMbInput, setSizeMbInput] = useState<string>("0");
  const targetMb: number | null = sizeMbValue <= 0 ? null : sizeMbValue;
  const [allowAutoDownscale, setAllowAutoDownscale] = useState(true);
  const [useCpuTwoPass, setUseCpuTwoPass] = useState(false);
  const [plan, setPlan] = useState<CompressionPlan | null>(null);

  const [exporting, setExporting] = useState(false);
  const [exportProgress, setExportProgress] = useState(0);
  const [lastExport, setLastExport] = useState<ExportResult | null>(initialExportResult);
  const [lastExportSignature, setLastExportSignature] = useState<string | null>(null);
  const [copiedFlash, setCopiedFlash] = useState(false);
  const [exportError, setExportError] = useState<string | null>(null);

  const timelineRef = useRef<HTMLDivElement | null>(null);
  const [dragState, setDragState] = useState<
    | { kind: "playhead"; wasPlaying: boolean }
    | {
        kind: "trim-start" | "trim-end";
        clipIndex: number;
        startX: number;
        initialValue: number;
        minBound: number;
        maxBound: number;
        pxPerSec: number;
      }
    | null
  >(null);
  const [trimPreview, setTrimPreview] = useState<{
    clipIndex: number;
    kind: "trim-start" | "trim-end";
    value: number;
  } | null>(null);
  const [toolsWidth, setToolsWidth] = useState<number>(() =>
    readStoredNumber(TOOLS_WIDTH_KEY, DEFAULT_TOOLS_WIDTH, MIN_TOOLS_WIDTH, MAX_TOOLS_WIDTH)
  );
  const [configCollapsed, setConfigCollapsed] = useState<boolean>(() =>
    readStoredBoolean(TOOLS_COLLAPSED_KEY, false)
  );
  const [resizingTools, setResizingTools] = useState(false);
  const [previewVolume, setPreviewVolume] = useState<number>(() =>
    readStoredNumber(EDITOR_VOLUME_KEY, 1, 0, 3)
  );
  const [previewMuted, setPreviewMuted] = useState(false);

  useEffect(() => {
    writeStoredValue(EDITOR_VOLUME_KEY, previewVolume);
  }, [previewVolume]);

  useEffect(() => {
    writeStoredValue(TOOLS_COLLAPSED_KEY, configCollapsed);
  }, [configCollapsed]);

  // Demux independent .m4a tracks in <50ms + generate/load cached timeline filmstrip
  useEffect(() => {
    let active = true;
    setFilmstripPath(null);
    if (clip.audioTracks.length > 0) {
      api
        .prepareAudioPreviews(clip.path, clip.id, clip.audioTracks.length)
        .then((paths) => {
          if (active) setAudioPreviewPaths(paths);
        })
        .catch(() => {
          if (active) setAudioPreviewPaths([]);
        });
    }
    api
      .getTimelineFilmstrip(clip.path, clip.id, clip.durationSecs, 20)
      .then((stripPath) => {
        if (active) setFilmstripPath(stripPath);
      })
      .catch(() => {
        if (active) setFilmstripPath(null);
      });
    return () => {
      active = false;
    };
  }, [clip.id, clip.path, clip.durationSecs, clip.audioTracks.length]);

  const blanks = useMemo(
    () =>
      state.clips
        .filter((c) => c.kind === "blank")
        .map((c) => ({ start: c.start, end: c.end })),
    [state.clips]
  );
  const playableStart = state.clips.length > 0 ? state.clips[0].start : state.timeline.trimStart;
  const playableEnd =
    state.clips.length > 0
      ? state.clips[state.clips.length - 1].end
      : state.timeline.trimEnd;

  const { videoRef, playing, currentTime, inBlank, seekTo, play, pause, togglePlay, useEmbeddedAudio } =
    useMultiTrackPlayer({
      videoPath: clip.path,
      audioPreviewPaths,
      audioTracks,
      timeline: state.timeline,
      blanks,
      playableStart,
      playableEnd,
      previewVolume,
      previewMuted,
    });

  // Auto-select the clip under the playhead when selection is active and the playhead moves
  // (stays active across clip deletion so moving out of the new blank selects the next clip)
  const autoSelectActiveRef = useRef<boolean>(state.selectedIndex !== null);
  const prevPlayheadTimeRef = useRef<number>(currentTime);
  useEffect(() => {
    if (state.selectedIndex !== null) {
      autoSelectActiveRef.current = true;
    }
  }, [state.selectedIndex]);

  useEffect(() => {
    const prevTime = prevPlayheadTimeRef.current;
    prevPlayheadTimeRef.current = currentTime;
    if (Math.abs(currentTime - prevTime) < 0.0005) return;
    if (!autoSelectActiveRef.current) return;
    if (dragState && dragState.kind !== "playhead") return;

    const idx = state.clips.findIndex(
      (c, i) => currentTime >= c.start && (currentTime < c.end || i === state.clips.length - 1)
    );
    if (idx >= 0 && idx !== state.selectedIndex) {
      dispatch({ type: "SELECT_CLIP", index: idx });
    }
  }, [currentTime, state.selectedIndex, state.clips, dragState]);

  // Update exact compression plan preview from Rust whenever timeline/audio/target changes
  useEffect(() => {
    let active = true;
    api
      .previewCompressionPlan({
        timeline: state.timeline,
        audioTracks,
        targetMb,
        allowAutoDownscale,
        sourceWidth: clip.width,
        sourceHeight: clip.height,
        sourceFps: clip.fps,
      })
      .then((p) => {
        if (active) setPlan(p);
      })
      .catch(() => {
        if (active) setPlan(null);
      });
    return () => {
      active = false;
    };
  }, [state.timeline, audioTracks, targetMb, allowAutoDownscale, clip.width, clip.height, clip.fps]);

  // Listen for live FFmpeg export progress events
  useEffect(() => {
    const unlistenPromise = listen<number>("export-progress", (e) => {
      setExportProgress(e.payload);
    });
    return () => {
      unlistenPromise.then((fn) => fn());
    };
  }, []);

  // Backwards hotkey (default Shift) returns to Clips view
  useBackHotkey({ hotkey: backHotkey, onTrigger: onBack });

  // Editor keyboard shortcuts: Space (Play/Pause), W (Split), S (Delete all blanks), Q/E (Trim), D/Del (Delete), Ctrl+Z (Undo)
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.target as HTMLElement)?.tagName === "INPUT") return;

      if (e.code === "Space") {
        e.preventDefault();
        togglePlay();
      } else if (e.key.toLowerCase() === "w" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        dispatch({ type: "SPLIT_AT", time: currentTime });
      } else if (e.key.toLowerCase() === "s" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        dispatch({ type: "DELETE_ALL_BLANKS" });
      } else if (e.key.toLowerCase() === "q" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        const clipIdx = state.clips.findIndex(
          (c) => currentTime >= c.start && currentTime <= c.end
        );
        if (clipIdx >= 0) {
          dispatch({ type: "TRIM_CLIP_START", index: clipIdx, value: currentTime });
        }
      } else if (e.key.toLowerCase() === "e" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        const clipIdx = state.clips.findIndex(
          (c) => currentTime >= c.start && currentTime <= c.end
        );
        if (clipIdx >= 0) {
          dispatch({ type: "TRIM_CLIP_END", index: clipIdx, value: currentTime });
        }
      } else if (e.key.toLowerCase() === "z" && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        dispatch({ type: "UNDO" });
      } else if (
        (e.key === "Delete" ||
          e.key === "Backspace" ||
          (e.key.toLowerCase() === "d" && !e.ctrlKey && !e.metaKey && !e.altKey)) &&
        state.selectedIndex !== null
      ) {
        const idx = state.selectedIndex;
        const target = state.clips[idx];
        const canDeleteTarget =
          target &&
          (target.kind === "blank" || state.clips.filter((c) => c.kind === "clip").length > 1);
        if (canDeleteTarget) {
          e.preventDefault();
          autoSelectActiveRef.current = true;
          dispatch({ type: "DELETE_CLIP", index: idx });
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [togglePlay, currentTime, state.selectedIndex, state.clips]);

  const ripple = useMemo(() => buildRippleLayout(state.clips), [state.clips]);
  const keptSecs = ripple.keptDuration;
  const totalDur = Math.max(0.1, state.totalDuration);
  const totalVisualDur = ripple.totalVisualDuration;
  const visualPlayhead = sourceToVisualTime(currentTime, ripple);

  // Build crisp time ruler ticks based on visible timeline duration
  const rulerTicks = useMemo(() => {
    const majorStep =
      totalVisualDur <= 15 ? 2 : totalVisualDur <= 45 ? 5 : totalVisualDur <= 120 ? 10 : 15;
    const minorStep = majorStep / 5;
    const ticks: { posPct: number; label?: string; major: boolean }[] = [];
    const count = Math.floor(totalVisualDur / minorStep);
    for (let i = 0; i <= count; i++) {
      const t = i * minorStep;
      const posPct = (t / totalVisualDur) * 100;
      if (posPct > 99.5) break;
      const isMajor = i % 5 === 0;
      ticks.push({
        posPct,
        major: isMajor,
        label: isMajor ? formatShortDuration(t) : undefined,
      });
    }
    return ticks;
  }, [totalVisualDur]);

  // Timeline mouse drag handling (live trim preview committed on release + smooth playhead scrub)
  useEffect(() => {
    if (!dragState) return;
    let latestPreview = dragState.kind === "playhead" ? 0 : dragState.initialValue;
    let cancelled = false;

    const onMove = (e: MouseEvent) => {
      const el = timelineRef.current;
      if (!el) return;
      if (dragState.kind === "playhead") {
        const rect = el.getBoundingClientRect();
        const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
        const sourceT = visualToSourceTime(ratio * totalVisualDur, ripple);
        seekTo(sourceT);
      } else {
        const deltaSec = (e.clientX - dragState.startX) / Math.max(1, dragState.pxPerSec);
        const clamped = Math.max(
          dragState.minBound,
          Math.min(dragState.maxBound, dragState.initialValue + deltaSec)
        );
        latestPreview = clamped;
        setTrimPreview({
          clipIndex: dragState.clipIndex,
          kind: dragState.kind,
          value: clamped,
        });
        seekTo(clamped);
      }
    };
    const onUp = () => {
      if (dragState.kind === "playhead") {
        if (dragState.wasPlaying) {
          play();
        }
      } else if (!cancelled) {
        if (Math.abs(latestPreview - dragState.initialValue) >= 0.01) {
          dispatch({
            type: dragState.kind === "trim-start" ? "TRIM_CLIP_START" : "TRIM_CLIP_END",
            index: dragState.clipIndex,
            value: latestPreview,
          });
        }
      }
      setTrimPreview(null);
      setDragState(null);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape" && dragState.kind !== "playhead") {
        cancelled = true;
        setTrimPreview(null);
        setDragState(null);
        seekTo(dragState.initialValue);
      }
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    window.addEventListener("blur", onUp);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      window.removeEventListener("blur", onUp);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [dragState, totalVisualDur, ripple, seekTo, play]);

  // Resizable Tools sidebar drag handling + preference persistence
  useEffect(() => {
    if (!resizingTools) return;
    let latestWidth = toolsWidth;
    const onMove = (e: MouseEvent) => {
      const next = Math.round(
        Math.max(MIN_TOOLS_WIDTH, Math.min(MAX_TOOLS_WIDTH, window.innerWidth - e.clientX))
      );
      latestWidth = next;
      setToolsWidth(next);
    };
    const onUp = () => {
      setResizingTools(false);
      writeStoredValue(TOOLS_WIDTH_KEY, latestWidth);
    };
    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, [resizingTools]);

  const commitSizeMbExpression = (raw: string) => {
    const trimmed = raw.trim();
    if (trimmed === "") {
      setSizeMbValue(0);
      setSizeMbInput("0");
      return;
    }
    const evaluated = evaluateMathExpression(trimmed);
    if (evaluated !== null) {
      if (evaluated <= 0) {
        setSizeMbValue(0);
        setSizeMbInput("0");
      } else {
        const clamped = Math.max(1, Math.min(500, Math.round(evaluated * 10) / 10));
        setSizeMbValue(clamped);
        setSizeMbInput(String(clamped));
      }
    } else {
      setSizeMbInput(String(sizeMbValue));
    }
  };

  const hasBlanks = state.clips.some((c) => c.kind === "blank");
  const clipCount = state.clips.filter((c) => c.kind === "clip").length;
  const posterUrl = getClipPosterUrl(clip, initialPoster);

  const exportRequest: ExportRequest = useMemo(
    () => ({
      inputPath: clip.path,
      outputPath: clip.path,
      timeline: state.timeline,
      audioTracks,
      targetMb,
      allowAutoDownscale,
      useCpuTwoPass,
      sourceWidth: clip.width,
      sourceHeight: clip.height,
      sourceFps: clip.fps,
    }),
    [
      clip.path,
      clip.width,
      clip.height,
      clip.fps,
      state.timeline,
      audioTracks,
      targetMb,
      allowAutoDownscale,
      useCpuTwoPass,
    ]
  );

  const currentExportSignature = useMemo(
    () =>
      JSON.stringify({
        timeline: state.timeline,
        audioTracks,
        targetMb,
        allowAutoDownscale,
        useCpuTwoPass,
      }),
    [state.timeline, audioTracks, targetMb, allowAutoDownscale, useCpuTwoPass]
  );

  // When reopened right after an in-place save, mark the fresh clip state as already up-to-date
  // so clicking again copies immediately until the user makes another edit.
  const initialSignatureRef = useRef<string>(currentExportSignature);
  const initialSigSetRef = useRef(false);
  useEffect(() => {
    if (initialExportResult && !initialSigSetRef.current) {
      initialSigSetRef.current = true;
      setLastExportSignature(currentExportSignature);
    }
  }, [initialExportResult, currentExportSignature]);

  const exportIsUpToDate =
    lastExport !== null && lastExportSignature === currentExportSignature;

  // Quietly pre-bake edited clip in the background 120ms after the user stops tweaking,
  // so clicking Export & Copy swaps the file atomically and copies to clipboard almost instantly.
  useEffect(() => {
    if (exporting || exportIsUpToDate || dragState !== null) return;
    if (currentExportSignature === initialSignatureRef.current) return;

    const timer = window.setTimeout(() => {
      api.prebakeExport(exportRequest, currentExportSignature).catch(() => {});
    }, 120);

    return () => window.clearTimeout(timer);
  }, [exportRequest, currentExportSignature, exporting, exportIsUpToDate, dragState]);

  // Clean up any staged pre-bake temp file when leaving the editor
  useEffect(() => {
    return () => {
      api.clearPrebake().catch(() => {});
    };
  }, []);

  const handlePrimaryExportOrCopy = async () => {
    if (exportIsUpToDate && lastExport) {
      setExportError(null);
      try {
        await api.copyClipToClipboard(lastExport.outputPath);
        setCopiedFlash(true);
        window.setTimeout(() => setCopiedFlash(false), 2000);
      } catch (err) {
        setExportError(String(err));
      }
      return;
    }

    setExporting(true);
    setExportProgress(0);
    setExportError(null);
    setLastExport(null);
    setLastExportSignature(null);

    const sigAtStart = currentExportSignature;
    const startedAt = performance.now();

    try {
      const rawRes = await api.exportClip(exportRequest, true, sigAtStart);
      const res: ExportResult = {
        ...rawRes,
        exportElapsedSecs: (performance.now() - startedAt) / 1000,
      };
      setLastExport(res);
      setLastExportSignature(sigAtStart);
      onExportComplete(res);
    } catch (err) {
      setExportError(String(err));
    } finally {
      setExporting(false);
    }
  };

  return (
    <div className="flex h-full flex-col bg-zinc-950 text-zinc-100">
      {/* Header */}
      <header className="flex shrink-0 items-center justify-between border-b border-zinc-800 bg-zinc-900/90 px-4 py-2">
        <div className="flex items-center gap-3 min-w-0">
          <button
            onClick={onBack}
            className={cx(ui.button.secondary, "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium")}
            title={backHotkey ? `Back to Clips (${backHotkey})` : "Back to Clips"}
          >
            <ArrowLeft className="h-3.5 w-3.5" />
            Clips
          </button>
          <div className="min-w-0">
            <h2 className="truncate text-sm font-semibold text-zinc-100">{clip.fileName}</h2>
            <p className="text-[11px] text-zinc-400">
              {clip.width}×{clip.height} @ {Math.round(clip.fps)}fps • Kept:{" "}
              <span className="font-medium text-zinc-200">{formatTime(keptSecs)}</span> /{" "}
              {formatTime(totalDur)}
            </p>
          </div>
        </div>

        <div className="flex items-center gap-2 text-[11px] text-zinc-400">
          <span><Kbd>Space</Kbd> Play</span>
          <span><Kbd>W</Kbd> Split</span>
          <span><Kbd>D</Kbd> Delete</span>
          <span><Kbd>S</Kbd> Blanks</span>
          <span><Kbd>Q</Kbd>/<Kbd>E</Kbd> Trim</span>
          <span><Kbd>Ctrl+Z</Kbd> Undo</span>
        </div>
      </header>

      {/* Main 2-Column Workspace: Preview + Timeline (Left) | Collapsible Config Sidebar (Right) */}
      <div className="flex min-h-0 flex-1 overflow-hidden">
        {/* Left: Video Preview + Compact Filmstrip Timeline Dock */}
        <div className="flex min-w-0 flex-1 flex-col">
          {/* Video Preview Canvas (Poster & video share identical h-full w-full object-contain box for zero size jump) */}
          <div className="relative flex min-h-0 flex-1 items-center justify-center bg-black p-3">
            <div className="relative h-full w-full">
              {posterUrl && (
                <img
                  src={posterUrl}
                  alt=""
                  className={`pointer-events-none absolute inset-0 h-full w-full object-contain transition-opacity duration-150 ${
                    videoReady ? "opacity-0" : "opacity-100"
                  }`}
                />
              )}
              <video
                ref={videoRef}
                src={mediaUrl(clip.path, clip.id)}
                poster={posterUrl ?? undefined}
                muted={!useEmbeddedAudio || previewMuted}
                playsInline
                onLoadedMetadata={(e) => {
                  if (initialTime > 0 && Number.isFinite(e.currentTarget.duration)) {
                    const clamped = Math.min(initialTime, Math.max(0, e.currentTarget.duration - 0.05));
                    seekTo(clamped);
                  }
                }}
                onLoadedData={() => setVideoReady(true)}
                onClick={togglePlay}
                className={`h-full w-full cursor-pointer rounded-chip object-contain transition-opacity duration-150 ${
                  videoReady && !inBlank ? "opacity-100" : "opacity-0"
                }`}
              />
              {inBlank && (
                <div
                  onClick={togglePlay}
                  className="absolute inset-0 cursor-pointer bg-black"
                />
              )}
            </div>
          </div>

          {/* Compact Timeline & Transport Dock */}
          <div className="flex shrink-0 flex-col border-t border-zinc-800 bg-zinc-900/95">
        {/* Playback & Cut Toolbar (framed with bottom border to mark the top boundary of the playback ruler) */}
        <div className={cx("grid grid-cols-3 items-center gap-3", ui.card.toolbar)}>
          <div
            className="flex items-center gap-2"
            title="Editor preview volume only (0%–300%) — does not affect exported clip audio"
          >
            <button
              onClick={() => setPreviewMuted((m) => !m)}
              className={cx(
                "flex h-7 w-7 shrink-0 items-center justify-center rounded-control transition",
                previewMuted || previewVolume === 0
                  ? "bg-red-950/70 text-red-400 hover:bg-red-900/60"
                  : "bg-zinc-800 text-zinc-300 hover:bg-zinc-700"
              )}
              title={previewMuted ? "Unmute editor preview" : "Mute editor preview"}
            >
              {previewMuted || previewVolume === 0 ? (
                <VolumeX className="h-3.5 w-3.5" />
              ) : (
                <Volume2 className="h-3.5 w-3.5" />
              )}
            </button>
            <input
              type="range"
              min={0}
              max={3}
              step={0.05}
              value={previewMuted ? 0 : previewVolume}
              onChange={(e) => {
                const next = Number(e.target.value);
                setPreviewVolume(next);
                if (next > 0 && previewMuted) setPreviewMuted(false);
              }}
              className={cx("w-28", ui.input.range)}
              aria-label="Editor preview volume"
            />
            <span className="w-10 font-mono text-[10px] text-zinc-400">
              {previewMuted ? "0%" : `${Math.round(previewVolume * 100)}%`}
            </span>
          </div>
          <div className="flex items-center justify-center gap-2.5">
            <button
              onClick={togglePlay}
              className={cx(ui.button.primary, "flex h-8 w-8 items-center justify-center")}
              title="Bind: Space"
            >
              {playing ? <Pause className="h-4 w-4" /> : <Play className="h-4 w-4" />}
            </button>
            <span className="font-mono text-xs text-zinc-200">
              {formatTime(currentTime)} <span className="text-zinc-500">/ {formatTime(totalDur)}</span>
            </span>
          </div>

          <div className="flex items-center justify-end gap-1.5">
            <button
              onClick={() => dispatch({ type: "SPLIT_AT", time: currentTime })}
              className={cx(ui.button.secondary, "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium")}
              title="Bind: W"
            >
              <Scissors className="h-3.5 w-3.5 text-zinc-300" />
              Split
            </button>
            {hasBlanks && (
              <button
                onClick={() => dispatch({ type: "DELETE_ALL_BLANKS" })}
                className={cx(ui.button.secondary, "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium")}
                title="Bind: S"
              >
                <Eraser className="h-3.5 w-3.5 text-zinc-300" />
                Clear Blanks
              </button>
            )}
            <button
              onClick={() => dispatch({ type: "UNDO" })}
              disabled={state.history.length === 0}
              className={cx(ui.button.secondary, "flex items-center gap-1 px-2.5 py-1.5 text-xs")}
              title="Bind: Ctrl+Z"
            >
              <Undo2 className="h-3.5 w-3.5" />
              Undo
            </button>
          </div>
        </div>

        {/* Interactive Per-Clip Filmstrip Timeline */}
        <div
          className="space-y-1 px-4 pt-2 pb-3"
          onMouseDown={() => {
            // Clicking outside any clip deselects the active clip frame
            autoSelectActiveRef.current = false;
            dispatch({ type: "SELECT_CLIP", index: null });
          }}
        >
          <div className="px-4 pt-1 pb-1.5">
            {/* Enlarged Clickable & Draggable Playback Ruler Zone separated by a clean divider line */}
            <div
              onMouseDown={(e) => {
                if (e.button !== 0) return;
                e.preventDefault();
                e.stopPropagation();
                const wasPlaying = playing;
                if (wasPlaying) {
                  pause();
                }
                const el = timelineRef.current ?? e.currentTarget;
                const rect = el.getBoundingClientRect();
                const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
                const sourceT = visualToSourceTime(ratio * totalVisualDur, ripple);
                seekTo(sourceT);
                setDragState({ kind: "playhead", wasPlaying });
              }}
              title="Click or drag ruler to scrub playback"
              className="relative mb-2.5 h-10 w-full cursor-ew-resize select-none border-b border-zinc-700/80 pb-1"
            >
              {rulerTicks.map((tk, idx) => (
                <div
                  key={idx}
                  style={{ left: `${tk.posPct}%` }}
                  className="pointer-events-none absolute bottom-1 flex flex-col items-start"
                >
                  {tk.label && (
                    <span className="-translate-x-1/2 font-mono text-[11px] leading-none text-zinc-400">
                      {tk.label}
                    </span>
                  )}
                  <div
                    className={`mt-1.5 w-px ${
                      tk.major ? "h-2.5 bg-zinc-400" : "h-1.5 bg-zinc-600"
                    }`}
                  />
                </div>
              ))}
              {/* Draggable Playhead cap on ruler */}
              <div
                style={{ left: `${(visualPlayhead / totalVisualDur) * 100}%` }}
                className="absolute bottom-0.5 z-30 h-3.5 w-3.5 -translate-x-1/2 cursor-grab rounded-t-[2px] rounded-b-full bg-white shadow active:cursor-grabbing"
              />
            </div>

            <div
              ref={timelineRef}
              className="relative h-12 w-full select-none"
            >
              {/* Independent Clip & Blank Instances — clicking selects THAT clip or blank */}
              {ripple.keptSegments.map((seg, i) => {
                const leftPct = (seg.visualStart / totalVisualDur) * 100;
                const widthPct = ((seg.visualEnd - seg.visualStart) / totalVisualDur) * 100;
                const segDur = Math.max(0.01, seg.range.end - seg.range.start);
                const isSelected = state.selectedIndex === i;
                const isBlank = seg.kind === "blank";
                const canDelete = isBlank || clipCount > 1;
                const deleteSegment = () => {
                  if (!canDelete) return;
                  autoSelectActiveRef.current = true;
                  dispatch({ type: "DELETE_CLIP", index: i });
                };
                const startTrim = (kind: "trim-start" | "trim-end", e: React.MouseEvent) => {
                  e.stopPropagation();
                  pause();
                  const el = timelineRef.current;
                  const pxPerSec = el ? el.getBoundingClientRect().width / totalVisualDur : 10;
                  const initialValue = kind === "trim-start" ? seg.range.start : seg.range.end;
                  const { min: minBound, max: maxBound } = getTrimBounds(
                    state.clips,
                    totalDur,
                    i,
                    kind === "trim-start" ? "start" : "end"
                  );
                  setTrimPreview({ clipIndex: i, kind, value: initialValue });
                  setDragState({
                    kind,
                    clipIndex: i,
                    startX: e.clientX,
                    initialValue,
                    minBound,
                    maxBound,
                    pxPerSec,
                  });
                };

                const isTrimmingThis = trimPreview !== null && trimPreview.clipIndex === i;
                const leftInsetPct =
                  isTrimmingThis && trimPreview.kind === "trim-start"
                    ? Math.max(0, Math.min(100, ((trimPreview.value - seg.range.start) / segDur) * 100))
                    : 0;
                const rightInsetPct =
                  isTrimmingThis && trimPreview.kind === "trim-end"
                    ? Math.max(0, Math.min(100, ((seg.range.end - trimPreview.value) / segDur) * 100))
                    : 0;
                const previewDur = isTrimmingThis
                  ? trimPreview.kind === "trim-start"
                    ? Math.max(0.1, seg.range.end - trimPreview.value)
                    : Math.max(0.1, trimPreview.value - seg.range.start)
                  : segDur;
                const previewDelta = previewDur - segDur;

                return (
                  <div
                    key={`${seg.kind}-${seg.range.start.toFixed(3)}-${seg.range.end.toFixed(3)}-${i}`}
                    onMouseDown={(e) => {
                      e.stopPropagation();
                      dispatch({ type: "SELECT_CLIP", index: i });
                    }}
                    onDoubleClick={(e) => {
                      e.stopPropagation();
                      if (isSelected) deleteSegment();
                    }}
                    style={{
                      left: `calc(${leftPct}% + ${i > 0 ? 1 : 0}px)`,
                      width: `calc(${widthPct}% - ${ripple.keptSegments.length > 1 ? 2 : 0}px)`,
                    }}
                    className={`group absolute inset-y-0 cursor-pointer ${isSelected ? "z-20" : "z-10"}`}
                  >
                    {/* Content clipped cleanly inside this clip or blank instance */}
                    <div
                      className={`relative h-full w-full overflow-hidden rounded-[2px] ${
                        isBlank
                          ? isSelected
                            ? "border border-dashed border-zinc-200 bg-zinc-950/90"
                            : "border border-dashed border-zinc-700 bg-zinc-950/80 hover:border-zinc-500"
                          : isSelected
                            ? "bg-zinc-900"
                            : "border border-zinc-700/80 bg-zinc-900 hover:border-zinc-500"
                      }`}
                    >
                      {isBlank ? (
                        <div className="flex h-full w-full items-center justify-center bg-[repeating-linear-gradient(-45deg,rgba(63,63,70,0.22),rgba(63,63,70,0.22)_6px,transparent_6px,transparent_12px)]">
                          {widthPct > 8 && !isSelected && (
                            <span className="text-[10px] font-medium uppercase tracking-wider text-zinc-500">
                              Blank
                            </span>
                          )}
                        </div>
                      ) : filmstripPath ? (
                        <img
                          src={mediaUrl(filmstripPath)}
                          alt=""
                          draggable={false}
                          className={`pointer-events-none h-full max-w-none object-fill transition ${
                            isSelected
                              ? "brightness-100"
                              : "brightness-75 group-hover:brightness-95"
                          }`}
                          style={{
                            width: `${(totalDur / segDur) * 100}%`,
                            transform: `translateX(-${(seg.range.start / totalDur) * 100}%)`,
                          }}
                        />
                      ) : (
                        <div className="h-full w-full bg-zinc-800/60" />
                      )}

                      {leftInsetPct > 0 && (
                        <div
                          style={{ width: `${leftInsetPct}%` }}
                          className="pointer-events-none absolute inset-y-0 left-0 z-10 bg-black/75"
                        />
                      )}
                      {rightInsetPct > 0 && (
                        <div
                          style={{ width: `${rightInsetPct}%` }}
                          className="pointer-events-none absolute inset-y-0 right-0 z-10 bg-black/75"
                        />
                      )}

                      {isSelected && canDelete && widthPct > 5 && !isTrimmingThis && (
                        <button
                          onMouseDown={(e) => e.stopPropagation()}
                          onClick={(e) => {
                            e.stopPropagation();
                            deleteSegment();
                          }}
                          title={
                            isBlank
                              ? "Delete blank space (D / Del / S for all blanks)"
                              : "Delete clip to blank space (D / Del / Ctrl+Z to undo)"
                          }
                          className="absolute inset-0 m-auto flex h-6 w-6 items-center justify-center rounded-[2px] bg-black/80 text-zinc-200 opacity-90 shadow transition hover:bg-red-700 hover:text-white"
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                        </button>
                      )}
                    </div>

                    {/* Per-Clip/Blank Light-Gray-to-White Selection Frame + Independent Left/Right Trim Handles */}
                    {isSelected && (
                      <>
                        <div
                          style={{ left: `${leftInsetPct}%`, right: `${rightInsetPct}%` }}
                          className="pointer-events-none absolute -inset-y-[3px] z-20 border-y-[3px] border-zinc-200"
                        />
                        <div
                          onMouseDown={(e) => startTrim("trim-start", e)}
                          style={{ left: `${leftInsetPct}%` }}
                          className="absolute -inset-y-[3px] z-30 flex w-3.5 -translate-x-full cursor-ew-resize items-center justify-center rounded-l-[3px] bg-zinc-200 shadow-lg hover:bg-white"
                          title="Drag to trim start of this clip (Esc to cancel)"
                        >
                          <div className="h-5 w-1 rounded-[1px] bg-zinc-900/75" />
                        </div>
                        <div
                          onMouseDown={(e) => startTrim("trim-end", e)}
                          style={{ right: `${rightInsetPct}%` }}
                          className="absolute -inset-y-[3px] z-30 flex w-3.5 translate-x-full cursor-ew-resize items-center justify-center rounded-r-[3px] bg-zinc-200 shadow-lg hover:bg-white"
                          title="Drag to trim end of this clip (Esc to cancel)"
                        >
                          <div className="h-5 w-1 rounded-[1px] bg-zinc-900/75" />
                        </div>
                        {isTrimmingThis && (
                          <div
                            style={
                              trimPreview.kind === "trim-start"
                                ? { left: `${leftInsetPct}%` }
                                : { right: `${rightInsetPct}%` }
                            }
                            className={`pointer-events-none absolute -top-7 z-50 whitespace-nowrap rounded-[2px] bg-zinc-100 px-1.5 py-0.5 font-mono text-[10px] font-semibold text-zinc-950 shadow ${
                              trimPreview.kind === "trim-start"
                                ? "-translate-x-1/2"
                                : "translate-x-1/2"
                            }`}
                          >
                            {formatTime(previewDur)} (
                            {previewDelta >= 0 ? "+" : ""}
                            {previewDelta.toFixed(1)}s)
                          </div>
                        )}
                      </>
                    )}
                  </div>
                );
              })}

              {/* Playhead line connecting continuously from the ruler cap across the divider & clips */}
              <div
                style={{ left: `${(visualPlayhead / totalVisualDur) * 100}%` }}
                className="pointer-events-none absolute -top-3 -bottom-[3px] z-40 w-0.5 -translate-x-1/2 bg-white shadow"
              />
            </div>
          </div>
        </div>
          </div>
        </div>

        {/* Right: Collapsible & Resizable Config Sidebar */}
        {configCollapsed ? (
          <div className="flex shrink-0 flex-col items-center border-l border-zinc-800 bg-zinc-900/90 py-2.5 px-1.5">
            <button
              onClick={() => setConfigCollapsed(false)}
              className="flex flex-col items-center gap-2 rounded-control p-1.5 text-zinc-300 hover:bg-zinc-800 hover:text-white"
              title="Expand Config panel"
            >
              <PanelRightOpen className="h-4 w-4" />
              <span className="text-[10px] font-semibold uppercase tracking-wider [writing-mode:vertical-rl]">
                Config
              </span>
            </button>
          </div>
        ) : (
          <>
            {/* Draggable Sidebar Resize Handle */}
            <div
              onMouseDown={(e) => {
                e.preventDefault();
                setResizingTools(true);
              }}
              onDoubleClick={() => {
                setToolsWidth(DEFAULT_TOOLS_WIDTH);
                writeStoredValue(TOOLS_WIDTH_KEY, DEFAULT_TOOLS_WIDTH);
              }}
              title="Drag left/right to resize Config panel (double-click to reset)"
              className={cx(
                "w-1.5 shrink-0 cursor-col-resize border-l border-zinc-800 transition-colors",
                resizingTools ? "bg-accent-bright" : "bg-transparent hover:bg-accent-bright-hover"
              )}
            />

            <aside
              style={{ width: `${toolsWidth}px` }}
              className="flex shrink-0 flex-col bg-zinc-900/90"
            >
              <div className="flex items-center justify-between border-b border-zinc-800 px-3.5 py-2">
                <div className="flex items-center gap-2 min-w-0">
                  <button
                    onClick={() => setConfigCollapsed(true)}
                    className="rounded-chip p-1 text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                    title="Collapse Config panel"
                  >
                    <PanelRightClose className="h-3.5 w-3.5" />
                  </button>
                  <span className="text-xs font-semibold uppercase tracking-wider text-zinc-200">
                    Config
                  </span>
                </div>
                {plan && (
                  <span className="truncate text-[11px] font-medium text-zinc-400">
                    {plan.streamCopy
                      ? "Lossless Copy"
                      : `${plan.outputHeight}p${Math.round(plan.outputFps)}${
                          plan.videoKbps ? ` • ${(plan.videoKbps / 1000).toFixed(1)} Mbps` : ""
                        }`}
                  </span>
                )}
              </div>

              <div className="flex-1 space-y-3 overflow-y-auto p-3.5">
                {/* Audios */}
                <SectionCard variant="sidebar" className="space-y-2.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-xs font-semibold text-zinc-200">Audios</span>
                    <div className="flex items-center gap-1.5">
                      {(soloIndices.length > 0 || audioTracks.some((t) => t.muted)) && (
                        <button
                          onClick={() => {
                            setSoloIndices([]);
                            setAudioTracks((prev) => prev.map((t) => ({ ...t, muted: false })));
                          }}
                          className="rounded-chip bg-zinc-800 px-1.5 py-0.5 text-[10px] font-medium text-zinc-300 hover:bg-zinc-700 hover:text-white"
                          title="Unmute all audio tracks"
                        >
                          All On
                        </button>
                      )}
                      <span className="text-[10px] text-zinc-500">Live + Export</span>
                    </div>
                  </div>
                  <div className="space-y-3">
                    {audioTracks.length === 0 ? (
                      <p className="text-[11px] text-zinc-500">No audio captured in this clip.</p>
                    ) : (
                      audioTracks.map((track, idx) => {
                      const isSoloed = soloIndices.includes(idx);
                      const toggleOnly = () => {
                        const nextSolo = isSoloed
                          ? soloIndices.filter((i) => i !== idx)
                          : [...soloIndices, idx];
                        setSoloIndices(nextSolo);
                        if (nextSolo.length === 0) {
                          setAudioTracks((prev) => prev.map((t) => ({ ...t, muted: false })));
                        } else {
                          setAudioTracks((prev) =>
                            prev.map((t, i) => ({ ...t, muted: !nextSolo.includes(i) }))
                          );
                        }
                      };
                      return (
                        <div key={track.trackIndex} className="space-y-1">
                          <div className="flex items-center justify-between gap-2">
                            <div className="flex items-center gap-1.5 min-w-0">
                              <button
                                onClick={() => {
                                  setSoloIndices([]);
                                  setAudioTracks((prev) =>
                                    prev.map((t, i) => (i === idx ? { ...t, muted: !t.muted } : t))
                                  );
                                }}
                                className={cx(
                                  "rounded-chip p-1 transition",
                                  track.muted
                                    ? "bg-red-950/80 text-red-400 hover:bg-red-900/70"
                                    : "bg-zinc-800 text-zinc-200 hover:bg-zinc-700"
                                )}
                                title={track.muted ? "Unmute track" : "Mute track"}
                              >
                                {track.muted ? (
                                  <VolumeX className="h-3.5 w-3.5" />
                                ) : (
                                  <Volume2 className="h-3.5 w-3.5" />
                                )}
                              </button>
                              {audioTracks.length > 1 && (
                                <button
                                  onClick={toggleOnly}
                                  className={cx(
                                    "shrink-0 rounded-chip px-1.5 py-0.5 text-[10px] font-semibold transition",
                                    isSoloed
                                      ? "bg-zinc-200 text-zinc-950"
                                      : "bg-zinc-800/80 text-zinc-400 hover:bg-zinc-700 hover:text-zinc-200"
                                  )}
                                  title={
                                    isSoloed
                                      ? "Remove from keep-only selection"
                                      : "Keep only this track (click additional tracks to keep multiple)"
                                  }
                                >
                                  Only
                                </button>
                              )}
                              <span className="truncate text-xs text-zinc-200">{track.label}</span>
                            </div>
                            <span className="font-mono text-[11px] text-zinc-400">
                              {track.muted ? "MUTE" : `${Math.round(track.volume * 100)}%`}
                            </span>
                          </div>
                          <input
                            type="range"
                            min={0}
                            max={2}
                            step={0.05}
                            disabled={track.muted}
                            value={track.volume}
                            onChange={(e) => {
                              const vol = parseFloat(e.target.value);
                              setAudioTracks((prev) =>
                                prev.map((t, i) => (i === idx ? { ...t, volume: vol } : t))
                              );
                            }}
                            className={cx("h-1.5 w-full disabled:opacity-40", ui.input.range)}
                          />
                        </div>
                      );
                      })
                    )}
                  </div>
                </SectionCard>

                {/* Output Size Selection (0 = Original, 20 MB preset, or any custom MB value) */}
                <SectionCard variant="sidebar" className="space-y-2.5">
                  <div className="flex items-center justify-between">
                    <span className="text-xs font-semibold text-zinc-200">Output Size</span>
                    <span className="text-[10px] text-zinc-400">
                      {targetMb === null ? "Original" : `${targetMb} MB`}
                    </span>
                  </div>

                  <div className="grid grid-cols-2 gap-1.5">
                    <button
                      onClick={() => {
                        setSizeMbValue(0);
                        setSizeMbInput("0");
                      }}
                      className={cx(
                        "py-1.5 text-[11px] font-medium",
                        sizeMbValue === 0 ? ui.button.primary : ui.button.subtle
                      )}
                    >
                      Original
                    </button>
                    <button
                      onClick={() => {
                        setSizeMbValue(20);
                        setSizeMbInput("20");
                      }}
                      className={cx(
                        "py-1.5 text-[11px] font-medium",
                        sizeMbValue === 20 ? ui.button.primary : ui.button.subtle
                      )}
                    >
                      20 MB
                    </button>
                  </div>

                  <div
                    className={cx(
                      "flex items-center justify-between gap-1.5 rounded-control border px-2.5 py-1 transition",
                      sizeMbValue > 0 && sizeMbValue !== 20
                        ? "border-accent-border bg-zinc-900"
                        : "border-zinc-800 bg-zinc-900/60"
                    )}
                  >
                    <input
                      type="text"
                      inputMode="decimal"
                      value={sizeMbInput}
                      onChange={(e) => {
                        const raw = e.target.value;
                        setSizeMbInput(raw);
                        if (raw.trim() === "") {
                          setSizeMbValue(0);
                          return;
                        }
                        const parsed = evaluateMathExpression(raw);
                        if (parsed !== null) {
                          if (parsed <= 0) {
                            setSizeMbValue(0);
                          } else if (parsed >= 1 && parsed <= 500) {
                            setSizeMbValue(Math.round(parsed * 10) / 10);
                          }
                        }
                      }}
                      onBlur={() => commitSizeMbExpression(sizeMbInput)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          commitSizeMbExpression(sizeMbInput);
                          e.currentTarget.blur();
                        }
                      }}
                      onWheel={(e) => {
                        e.preventDefault();
                        const delta = e.deltaY < 0 ? 1 : -1;
                        const next = Math.max(0, Math.min(500, Math.round(sizeMbValue + delta)));
                        setSizeMbValue(next);
                        setSizeMbInput(String(next));
                      }}
                      placeholder="0 = Original (or e.g. 2+2)"
                      title="0 = Original. Scroll mousewheel to adjust, or type math like 2+2 and press Enter"
                      className="w-full bg-transparent font-mono text-xs text-zinc-100 placeholder-zinc-500 outline-none"
                    />
                    <span className="text-[11px] text-zinc-400">MB</span>
                  </div>
                </SectionCard>

                {/* Export Options */}
                <SectionCard variant="sidebar" className="space-y-2">
                  <span className="text-xs font-semibold text-zinc-200">Export Options</span>
                  <div className="flex flex-col gap-2 text-[11px] text-zinc-400">
                    <label
                      className={cx(
                        "flex cursor-pointer items-center gap-2 transition",
                        targetMb === null ? "opacity-50" : "opacity-100"
                      )}
                      title="Automatically lowers FPS or resolution when compressing long clips into small MB targets"
                    >
                      <input
                        type="checkbox"
                        checked={allowAutoDownscale}
                        onChange={(e) => setAllowAutoDownscale(e.target.checked)}
                        className={ui.input.checkbox}
                      />
                      Auto-scale resolution for crisp quality
                    </label>
                    <label
                      className="flex cursor-pointer items-center gap-2"
                      title="Encodes on CPU (x264) instead of hardware GPU encoder — slower, slightly cleaner at very low bitrates"
                    >
                      <input
                        type="checkbox"
                        checked={useCpuTwoPass}
                        onChange={(e) => setUseCpuTwoPass(e.target.checked)}
                        className={ui.input.checkbox}
                      />
                      CPU x264 (slower)
                    </label>
                  </div>
                </SectionCard>
              </div>

              {/* Pinned Export Footer */}
              <div className="space-y-2 border-t border-zinc-800 bg-zinc-950/85 p-3.5">
                {exporting && (
                  <div className="h-1.5 w-full overflow-hidden rounded-chip bg-zinc-800">
                    <div
                      className="h-full bg-accent-bright transition-all"
                      style={{ width: `${Math.max(5, Math.round(exportProgress * 100))}%` }}
                    />
                  </div>
                )}

                {exportError && (
                  <p
                    className={`text-[11px] ${
                      exportError.includes("cancelled") ? "text-zinc-400" : "text-red-400"
                    }`}
                  >
                    {exportError}
                  </p>
                )}

                {lastExport && (
                  <div className="flex items-start gap-1.5 text-[11px] text-emerald-400">
                    <Check className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                    <span>
                      {copiedFlash
                        ? "Copied to clipboard"
                        : `Exported ${formatDecimalMb(lastExport.bytesWritten)} (${formatReadableDuration(lastExport.exportElapsedSecs ?? lastExport.keptDurationSecs)})`}
                    </span>
                  </div>
                )}

                {exporting ? (
                  <div className="space-y-2">
                    <button
                      disabled
                      className="flex w-full items-center justify-center gap-1.5 rounded-control bg-accent/70 py-2 text-xs font-semibold text-zinc-200"
                    >
                      <Copy className="h-3.5 w-3.5" />
                      Exporting {Math.round(exportProgress * 100)}%...
                    </button>
                    <button
                      onClick={() => api.cancelExport()}
                      className={cx(
                        ui.button.danger,
                        "flex w-full items-center justify-center gap-1.5 py-1.5 text-xs font-semibold"
                      )}
                    >
                      <X className="h-3.5 w-3.5" />
                      Cancel Export
                    </button>
                  </div>
                ) : (
                  <>
                    <button
                      onClick={handlePrimaryExportOrCopy}
                      className={cx(
                        "flex w-full items-center justify-center gap-1.5 py-2 text-xs font-semibold",
                        exportIsUpToDate ? ui.button.success : ui.button.primary
                      )}
                    >
                      <Copy className="h-3.5 w-3.5" />
                      {exportIsUpToDate ? "Copy Export" : "Export & Copy"}
                    </button>
                    <button
                      onClick={() => api.revealClipInExplorer(lastExport?.outputPath ?? clip.path)}
                      className={cx(
                        ui.button.secondary,
                        "flex w-full items-center justify-center gap-1.5 py-1.5 text-xs font-medium"
                      )}
                    >
                      <FolderOpen className="h-3.5 w-3.5" />
                      Folder Location
                    </button>
                  </>
                )}
              </div>
            </aside>
          </>
        )}
      </div>
    </div>
  );
};
