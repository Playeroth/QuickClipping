import React, { useCallback, useEffect, useMemo, useReducer, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { Maximize2, Minimize2 } from "lucide-react";
import {
  api,
  getClipPosterUrl,
  mediaUrl,
  type AudioTrackMix,
  type ClipInfo,
  type CompressionPlan,
  type CutoutRect,
  type ExportDestination,
  type ExportRequest,
  type ExportResult,
  type ZoomOverlay,
} from "../types/ipc";
import {
  buildRippleLayout,
  createInitialEditorState,
  editorReducer,
  findPlayheadTargetIndex,
  findTrimTargetIndex,
  getKeptDuration,
  getPlayableBounds,
  getTrimBounds,
  sourceToVisualTime,
  visualToSourceTime,
  windowAround,
} from "../state/editorReducer";
import { isTextEntry, useBackHotkey } from "../hooks/useBackHotkey";
import { useMultiTrackPlayer } from "../hooks/useMultiTrackPlayer";
import { useRegionDrag } from "../hooks/useRegionDrag";
import { EditorConfigSidebar } from "./editor/EditorConfigSidebar";
import { EditorHeader } from "./editor/EditorHeader";
import { EditorTimelineDock, KEEP_LENGTHS } from "./editor/EditorTimelineDock";
import { RegionOverlayLayer, type OverlayMode } from "./editor/RegionOverlayLayer";
import { evaluateMathExpression, formatDecimalMb, formatShortDuration, isSamePath } from "../utils/format";
import { COPY_SIZE_KEY, DEFAULT_COPY_MB, MAX_COPY_SECS } from "../utils/copyLimits";
import { magnifiedRect } from "../utils/regionGeometry";
import { readStoredBoolean, readStoredNumber, writeStoredValue } from "../utils/storage";

interface QuickEditorProps {
  clip: ClipInfo;
  isPending?: boolean;
  pendingError?: string | null;
  backHotkey?: string;
  initialPoster?: string | null;
  initialTime?: number;
  initialExportResult?: ExportResult | null;
  startNearEnd?: boolean;
  /** Index in the clip list (newest first), or -1 while the clip is still being saved. */
  position: number;
  clipCount: number;
  onGoToClip: (index: number) => void;
  onDeleteClip: () => void;
  /** File name of the clip just deleted from the editor, to offer bringing it back. */
  deletedName?: string | null;
  onRestoreDeleted: () => void;
  onBack: () => void;
  onExportComplete: (result: ExportResult) => void;
}

const TOOLS_WIDTH_KEY = "quickclipping.configPanelWidth";
const TOOLS_COLLAPSED_KEY = "quickclipping.configPanelCollapsed";
const EDITOR_VOLUME_KEY = "quickclipping.editorPreviewVolumeV2";
const DEFAULT_TOOLS_WIDTH = 320;
const MIN_TOOLS_WIDTH = 240;
const MAX_TOOLS_WIDTH = 520;
/** A clip opened right after saving starts this close to its end. */
const START_BEFORE_END_SECS = 20;


export const QuickEditor: React.FC<QuickEditorProps> = ({
  clip,
  isPending = false,
  pendingError = null,
  backHotkey = "Escape",
  initialPoster = null,
  initialTime = 0,
  initialExportResult = null,
  startNearEnd = false,
  position,
  clipCount: libraryCount,
  onGoToClip,
  onDeleteClip,
  deletedName = null,
  onRestoreDeleted,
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
  const [audioPreviewPaths, setAudioPreviewPaths] = useState<string[]>(() => {
    const pre = clip.audioTracks.map((t) => t.previewPath);
    return pre.length > 0 && pre.every((p): p is string => Boolean(p)) ? pre : [];
  });
  const [audioPreviewFailed, setAudioPreviewFailed] = useState(false);
  const [filmstripPath, setFilmstripPath] = useState<string | null>(null);
  const [waveformPath, setWaveformPath] = useState<string | null>(null);
  const [videoReady, setVideoReady] = useState(false);
  const didAutoPlayRef = useRef(false);
  const didApplyInitialTimeRef = useRef(false);
  const videoReadyRafRef = useRef<number | null>(null);
  const mountedWithExportRef = useRef(initialExportResult !== null);

  // Copies must fit in Discord, saved files keep the original quality: each has its own size
  const canCopy = getKeptDuration(state.timeline) <= MAX_COPY_SECS;
  const [sizes, setSizes] = useState(() => ({
    copy: readStoredNumber(COPY_SIZE_KEY, DEFAULT_COPY_MB, 0, 500),
    file: 0,
  }));
  const sizeMbValue = canCopy ? sizes.copy : sizes.file;
  const setSizeMbValue = useCallback(
    (value: number) => {
      setSizes((prev) => (canCopy ? { ...prev, copy: value } : { ...prev, file: value }));
      if (canCopy) writeStoredValue(COPY_SIZE_KEY, value);
    },
    [canCopy]
  );
  const [sizeMbInput, setSizeMbInput] = useState<string>(String(sizeMbValue));
  useEffect(() => {
    setSizeMbInput(String(canCopy ? sizes.copy : sizes.file));
    // Only when switching between the two, never while the user is typing
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [canCopy]);
  const targetMb: number | null = sizeMbValue <= 0 ? null : sizeMbValue;
  const [allowAutoDownscale, setAllowAutoDownscale] = useState(true);
  const [useCpuTwoPass, setUseCpuTwoPass] = useState(false);
  const [plan, setPlan] = useState<CompressionPlan | null>(null);

  const [exporting, setExporting] = useState(false);
  const [exportProgress, setExportProgress] = useState(0);
  const [lastExport, setLastExport] = useState<ExportResult | null>(initialExportResult);
  const [lastExportSignature, setLastExportSignature] = useState<string | null>(null);
  const [lastDestination, setLastDestination] = useState<ExportDestination>("clipboard");
  // Short message over the video, visible even with the side panel closed
  const [toast, setToast] = useState<{ tone: "ok" | "info" | "error"; text: string } | null>(
    deletedName ? { tone: "info", text: `${deletedName} is in the Recycle Bin. Ctrl+Z brings it back` } : null
  );
  const [exportingTo, setExportingTo] = useState<ExportDestination | null>(null);
  const [lastEdit, setLastEdit] = useState<string | null>(null);
  const currentEditRef = useRef<string | null>(null);
  const [exportError, setExportError] = useState<string | null>(null);

  const timelineRef = useRef<HTMLDivElement | null>(null);
  const [timelineWidthPx, setTimelineWidthPx] = useState(800);
  const videoBoxRef = useRef<HTMLDivElement | null>(null);
  const [videoContentSize, setVideoContentSize] = useState<{ width: number; height: number } | null>(null);
  const [zoomedPreview, setZoomedPreview] = useState(false);
  const [overlayMode, setOverlayMode] = useState<OverlayMode>("none");
  const [cutouts, setCutouts] = useState<CutoutRect[]>([]);
  const [zoomOverlays, setZoomOverlays] = useState<ZoomOverlay[]>([]);
  const [croppingZoomIndex, setCroppingZoomIndex] = useState<number | null>(null);

  const [dragState, setDragState] = useState<
    | { kind: "playhead"; wasPlaying: boolean }
    | {
        kind: "slide";
        startX: number;
        start: number;
        length: number;
        clickTime: number;
        pxPerSec: number;
      }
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

  useEffect(() => {
    const el = timelineRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver((entries) => {
      const w = entries[0]?.contentRect.width;
      if (w && w > 0) setTimelineWidthPx(w);
    });
    ro.observe(el);
    setTimelineWidthPx(el.getBoundingClientRect().width || 800);
    return () => ro.disconnect();
  }, [zoomedPreview, configCollapsed]);
  const [previewVolume, setPreviewVolume] = useState<number>(() =>
    readStoredNumber(EDITOR_VOLUME_KEY, 1, 0, 5)
  );
  const [previewMuted, setPreviewMuted] = useState(false);

  useEffect(() => {
    writeStoredValue(EDITOR_VOLUME_KEY, previewVolume);
  }, [previewVolume]);

  useEffect(() => {
    writeStoredValue(TOOLS_COLLAPSED_KEY, configCollapsed);
  }, [configCollapsed]);

  // Sync exact duration and audio track labels ONLY when a reserved editor hydrates from
  // isPending -> ready, preserving every split, delete, trim, and audio slider change.
  const pendingHydrationRef = useRef(isPending);
  const lastSyncedClipIdRef = useRef(clip.id);
  const pendingPostExportSyncRef = useRef(false);
  useEffect(() => {
    if (isPending || !pendingHydrationRef.current) return;
    pendingHydrationRef.current = false;
    lastSyncedClipIdRef.current = clip.id;
    if (clip.durationSecs > 0.1) {
      dispatch({ type: "SYNC_DURATION", totalDuration: clip.durationSecs });
    }
    if (clip.audioTracks.length > 0) {
      setAudioTracks((prev) => {
        if (prev.length === 0) {
          return clip.audioTracks.map((t) => ({
            trackIndex: t.trackIndex,
            label: t.label,
            muted: false,
            volume: 1.0,
          }));
        }
        return clip.audioTracks.map((t) => {
          const existing = prev.find((p) => p.trackIndex === t.trackIndex);
          return existing
            ? { ...existing, label: t.label }
            : { trackIndex: t.trackIndex, label: t.label, muted: false, volume: 1.0 };
        });
      });
    }
  }, [isPending, clip.id, clip.durationSecs, clip.audioTracks]);

  // Demux independent .m4a tracks (split from filmstrip so duration updates never reload audio blobs)
  useEffect(() => {
    if (isPending) return;
    setAudioPreviewFailed(false);
    if (clip.audioTracks.length === 0) {
      setAudioPreviewPaths((prev) => (prev.length === 0 ? prev : []));
      return;
    }
    const pre = clip.audioTracks.map((t) => t.previewPath);
    if (pre.every((p): p is string => Boolean(p))) {
      setAudioPreviewPaths((prev) =>
        prev.length === pre.length && prev.every((p, i) => p === pre[i]) ? prev : pre
      );
      return;
    }
    let active = true;
    api
      .prepareAudioPreviews(clip.path, clip.id, clip.audioTracks.length)
      .then((paths) => {
        if (!active) return;
        setAudioPreviewFailed(false);
        setAudioPreviewPaths((prev) =>
          prev.length === paths.length && prev.every((p, i) => p === paths[i]) ? prev : paths
        );
      })
      .catch(() => {
        if (active) {
          setAudioPreviewFailed(true);
          setAudioPreviewPaths((prev) => (prev.length === 0 ? prev : []));
        }
      });
    return () => {
      active = false;
    };
  }, [isPending, clip.id, clip.path, clip.audioTracks.length]);

  // Generate/load cached timeline filmstrip independently from audio track loading
  useEffect(() => {
    if (isPending) return;
    let active = true;
    setFilmstripPath(null);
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
  }, [isPending, clip.id, clip.path, clip.durationSecs]);

  // Loudness graph, so the loud moments can be found by looking
  useEffect(() => {
    setWaveformPath(null);
    if (isPending || clip.audioTracks.length === 0) return;
    let active = true;
    // Reads the whole file, so clips that are only being skipped over don't start it
    const timer = window.setTimeout(() => {
      api
        .getTimelineWaveform(clip.path, clip.id, clip.audioTracks.length)
        .then((path) => {
          if (active) setWaveformPath(path);
        })
        .catch(() => {});
    }, 150);
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [isPending, clip.id, clip.path, clip.audioTracks.length]);

  const blanks = useMemo(
    () =>
      state.clips
        .filter((c) => c.kind === "blank")
        .map((c) => ({ start: c.start, end: c.end })),
    [state.clips]
  );
  const { start: playableStart, end: playableEnd } = useMemo(
    () => getPlayableBounds(state.clips, state.timeline.trimStart, state.timeline.trimEnd),
    [state.clips, state.timeline.trimStart, state.timeline.trimEnd]
  );

  const { videoRef, playing, currentTime, inBlank, seekTo, play, pause, togglePlay, useEmbeddedAudio } =
    useMultiTrackPlayer({
      videoPath: clip.path,
      audioPreviewPaths,
      audioTracks,
      hasAudioTracks: clip.audioTracks.length > 0 && !audioPreviewFailed,
      timeline: state.timeline,
      blanks,
      playableStart,
      playableEnd,
      isTrimming: trimPreview !== null,
      previewVolume,
      previewMuted,
    });

  // A clip being saved has no video yet: place the playhead now so cuts already work there
  useEffect(() => {
    if (isPending && startNearEnd && clip.durationSecs > START_BEFORE_END_SECS * 1.5) {
      seekTo(clip.durationSecs - START_BEFORE_END_SECS);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const keepAround = useCallback(
    (seconds: number) => {
      if (seconds >= state.totalDuration) return;
      const { start, end } = windowAround(currentTime, seconds, state.totalDuration);
      dispatch({ type: "KEEP_WINDOW", start, end });
    },
    [currentTime, state.totalDuration]
  );
  const slideMovedRef = useRef(false);

  // Auto-select the clip under the playhead when selection is active and the playhead moves.
  // Blank spaces are only targeted after the user explicitly clicks a blank space.
  const autoSelectActiveRef = useRef<boolean>(state.selectedIndex !== null);
  const allowBlankTargetRef = useRef<boolean>(false);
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

    const idx = findPlayheadTargetIndex(state.clips, currentTime, allowBlankTargetRef.current);
    if (idx !== null && idx !== state.selectedIndex) {
      dispatch({ type: "SELECT_CLIP", index: idx });
    }
  }, [currentTime, state.selectedIndex, state.clips, dragState]);

  // Update exact compression plan preview from Rust whenever timeline/mute/target changes (debounced)
  const audioMuteSig = useMemo(
    () => audioTracks.map((t) => `${t.trackIndex}:${t.muted || t.volume <= 0.001 ? 0 : 1}`).join(","),
    [audioTracks]
  );
  const latestAudioTracksForPlanRef = useRef(audioTracks);
  latestAudioTracksForPlanRef.current = audioTracks;
  useEffect(() => {
    let active = true;
    const timer = window.setTimeout(() => {
      api
        .previewCompressionPlan({
          timeline: state.timeline,
          audioTracks: latestAudioTracksForPlanRef.current,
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
    }, 60);
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [state.timeline, audioMuteSig, targetMb, allowAutoDownscale, clip.width, clip.height, clip.fps]);

  // Listen for live FFmpeg export progress events
  useEffect(() => {
    const unlistenPromise = listen<number>("export-progress", (e) => {
      setExportProgress(Math.max(0.001, e.payload));
    });
    return () => {
      unlistenPromise.then((fn) => fn());
    };
  }, []);

  // Pause editor playback only when minimized or hidden to tray, keeping active playback
  // running when the window is unfocused (not in the foreground).
  useEffect(() => {
    const onVisibilityChange = () => {
      if (document.hidden) pause();
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    const unlistenPromise = listen("window-hidden-to-tray", () => {
      pause();
    });
    return () => {
      document.removeEventListener("visibilitychange", onVisibilityChange);
      unlistenPromise.then((fn) => fn());
    };
  }, [pause]);

  // Backwards hotkey (default Escape) returns to Clips view; let local Escape handlers win first
  const escapeHandledLocally =
    (dragState !== null && dragState.kind !== "playhead") ||
    zoomedPreview ||
    overlayMode !== "none";
  useBackHotkey({
    hotkey: backHotkey,
    onTrigger: onBack,
    enabled: !exporting && !(backHotkey.trim().toLowerCase() === "escape" && escapeHandledLocally),
  });

  // Editor keyboard shortcuts: Space (Play/Pause), W (Split), S (Delete all blanks), Q/E (Trim), D/Del (Delete), Ctrl+Z (Undo)
  const latestKeyStateRef = useRef({
    currentTime,
    clips: state.clips,
    selectedIndex: state.selectedIndex,
    canUndo: state.history.length > 0,
  });
  latestKeyStateRef.current = {
    currentTime,
    clips: state.clips,
    selectedIndex: state.selectedIndex,
    canUndo: state.history.length > 0,
  };
  // Assigned further down, once the export handlers exist
  const keyActionsRef = useRef({
    keepAround,
    exportPrimary: () => {},
    saveAs: () => {},
    toggleZoom: () => {},
    toggleHide: () => {},
    goTo: (_step: number) => {},
    deleteClip: () => {},
    restoreDeleted: () => {},
  });
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (isTextEntry(e.target)) return;
      const inputType = (e.target as HTMLInputElement | null)?.type;
      if (inputType === "checkbox" && e.code === "Space") return;
      const isArrow = e.key === "ArrowLeft" || e.key === "ArrowRight";
      if (inputType === "range" && isArrow) return;
      // Edits made during an export would be lost when the timeline resets to the exported clip
      if (exporting && e.key === "Escape") {
        e.preventDefault();
        api.cancelExport();
        return;
      }
      if (dragState !== null || exporting) return;
      const { currentTime: curTime, clips: curClips, selectedIndex: curSel } = latestKeyStateRef.current;
      const actions = keyActionsRef.current;
      const key = e.key.toLowerCase();
      const ctrl = e.ctrlKey || e.metaKey;
      const plain = !ctrl && !e.altKey && !e.shiftKey;
      const onButton = Boolean((e.target as HTMLElement | null)?.closest?.("button"));
      // One press, one action: holding these must not export twice or skip through clips
      const once = (run: () => void) => {
        e.preventDefault();
        if (!e.repeat) run();
      };
      const keepLength = KEEP_LENGTHS[Number(key) - 1];

      if ((key === "enter" && plain && !onButton) || (key === "c" && ctrl && !e.altKey && !e.shiftKey)) {
        once(actions.exportPrimary);
      } else if (key === "s" && ctrl && !e.altKey && !e.shiftKey) {
        once(actions.saveAs);
      } else if (e.key === "Delete" && e.shiftKey && !ctrl && !e.altKey) {
        once(actions.deleteClip);
      } else if (plain && keepLength !== undefined) {
        once(() => actions.keepAround(keepLength));
      } else if (plain && key === "z") {
        once(actions.toggleZoom);
      } else if (plain && key === "x") {
        once(actions.toggleHide);
      } else if (plain && (key === "n" || key === "p")) {
        once(() => actions.goTo(key === "n" ? 1 : -1));
      } else if (plain && (e.key === "Home" || e.key === "End") && inputType !== "range") {
        e.preventDefault();
        seekTo(e.key === "Home" ? 0 : Number.MAX_SAFE_INTEGER);
      } else if (e.code === "Space") {
        e.preventDefault();
        togglePlay();
      } else if (isArrow && !e.ctrlKey && !e.metaKey && !e.altKey) {
        e.preventDefault();
        const step = e.shiftKey ? 1 / Math.max(1, clip.fps) : 1;
        const layout = buildRippleLayout(curClips);
        const visual =
          sourceToVisualTime(curTime, layout) + (e.key === "ArrowLeft" ? -step : step);
        seekTo(
          visualToSourceTime(Math.max(0, Math.min(layout.totalVisualDuration, visual)), layout)
        );
      } else if (e.key.toLowerCase() === "w" && !e.ctrlKey && !e.metaKey && !e.altKey) {
        e.preventDefault();
        allowBlankTargetRef.current = false;
        dispatch({ type: "SPLIT_AT", time: curTime });
      } else if (e.key.toLowerCase() === "s" && !e.ctrlKey && !e.metaKey && !e.altKey) {
        e.preventDefault();
        allowBlankTargetRef.current = false;
        dispatch({ type: "DELETE_ALL_BLANKS" });
      } else if (plain && (key === "q" || key === "i")) {
        e.preventDefault();
        const clipIdx = findTrimTargetIndex(
          curClips,
          curTime,
          "start",
          allowBlankTargetRef.current
        );
        if (clipIdx >= 0) {
          dispatch({ type: "TRIM_CLIP_START", index: clipIdx, value: curTime });
        }
      } else if (plain && (key === "e" || key === "o")) {
        e.preventDefault();
        const clipIdx = findTrimTargetIndex(
          curClips,
          curTime,
          "end",
          allowBlankTargetRef.current
        );
        if (clipIdx >= 0) {
          dispatch({ type: "TRIM_CLIP_END", index: clipIdx, value: curTime });
        }
      } else if (e.key.toLowerCase() === "z" && (e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey) {
        e.preventDefault();
        if (latestKeyStateRef.current.canUndo) dispatch({ type: "UNDO" });
        else if (!e.repeat) actions.restoreDeleted();
      } else if (
        (e.key === "Delete" ||
          e.key === "Backspace" ||
          (e.key.toLowerCase() === "d" && !e.ctrlKey && !e.metaKey && !e.altKey)) &&
        curSel !== null
      ) {
        const idx = curSel;
        const targetClip = curClips[idx];
        const canDeleteTarget =
          targetClip &&
          (targetClip.kind === "blank" || curClips.filter((c) => c.kind === "clip").length > 1);
        if (canDeleteTarget) {
          e.preventDefault();
          autoSelectActiveRef.current = true;
          allowBlankTargetRef.current = false;
          dispatch({ type: "DELETE_CLIP", index: idx });
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [togglePlay, dragState, exporting, seekTo, clip.fps]);

  const ripple = useMemo(() => buildRippleLayout(state.clips), [state.clips]);
  const totalDur = Math.max(0.1, state.totalDuration);
  const totalVisualDur = ripple.totalVisualDuration;
  const visualPlayhead = sourceToVisualTime(currentTime, ripple);

  // Build crisp time ruler ticks based on visible timeline duration
  const rulerTicks = useMemo(() => {
    const majorStep =
      totalVisualDur <= 15 ? 2 : totalVisualDur <= 45 ? 5 : totalVisualDur <= 120 ? 10 : totalVisualDur <= 240 ? 15 : totalVisualDur <= 480 ? 30 : 60;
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
    let latestPreview =
      dragState.kind === "trim-start" || dragState.kind === "trim-end" ? dragState.initialValue : 0;
    let cancelled = false;

    const onMove = (e: MouseEvent) => {
      const el = timelineRef.current;
      if (!el) return;
      if (dragState.kind === "playhead") {
        const rect = el.getBoundingClientRect();
        const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
        // Removed parts can be visited too, to pick another moment from them
        seekTo(visualToSourceTime(ratio * totalVisualDur, ripple), true);
      } else if (dragState.kind === "slide") {
        // A few pixels of slack, so a plain click never moves the piece
        if (!slideMovedRef.current && Math.abs(e.clientX - dragState.startX) < 4) return;
        const start = Math.max(
          0,
          Math.min(
            totalDur - dragState.length,
            dragState.start + (e.clientX - dragState.startX) / dragState.pxPerSec
          )
        );
        dispatch({
          type: "KEEP_WINDOW",
          start,
          end: start + dragState.length,
          record: !slideMovedRef.current,
        });
        slideMovedRef.current = true;
        seekTo(start, true);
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
        seekTo(clamped, true);
      }
    };
    const onUp = (e: Event) => {
      if (dragState.kind === "playhead") {
        if (dragState.wasPlaying && e.type !== "blur") {
          play();
        }
      } else if (dragState.kind === "slide") {
        // Not dragged: it was a click on that moment
        if (!slideMovedRef.current && !cancelled && e.type !== "blur") {
          seekTo(dragState.clickTime, true);
        }
      } else if (!cancelled) {
        if (Math.abs(latestPreview - dragState.initialValue) >= 0.02) {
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
        e.stopPropagation();
        cancelled = true;
        setTrimPreview(null);
        setDragState(null);
        if (dragState.kind === "slide") {
          if (slideMovedRef.current) dispatch({ type: "UNDO" });
          seekTo(dragState.start, true);
        } else {
          seekTo(dragState.initialValue);
        }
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
  }, [dragState, totalVisualDur, totalDur, ripple, seekTo, play]);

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

  const commitSizeMbExpression = useCallback((raw: string) => {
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
  }, [sizeMbValue, setSizeMbValue]);

  const handleCollapseConfig = useCallback(() => setConfigCollapsed(true), []);
  const handleExpandConfig = useCallback(() => setConfigCollapsed(false), []);
  const handleStartResizeTools = useCallback(() => setResizingTools(true), []);
  const handleResetToolsWidth = useCallback(() => {
    setToolsWidth(DEFAULT_TOOLS_WIDTH);
    writeStoredValue(TOOLS_WIDTH_KEY, DEFAULT_TOOLS_WIDTH);
  }, []);
  const handleUnmuteAllAudio = useCallback(() => {
    setSoloIndices([]);
    setAudioTracks((prev) => prev.map((t) => ({ ...t, muted: false })));
  }, []);
  const handleToggleAudioMute = useCallback((idx: number) => {
    setSoloIndices([]);
    setAudioTracks((prev) =>
      prev.map((t, i) => (i === idx ? { ...t, muted: !t.muted } : t))
    );
  }, []);
  const handleToggleAudioOnly = useCallback(
    (idx: number) => {
      const nextSolo = soloIndices.includes(idx)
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
    },
    [soloIndices]
  );
  const handleChangeAudioVolume = useCallback((idx: number, volume: number) => {
    setAudioTracks((prev) =>
      prev.map((t, i) => (i === idx ? { ...t, volume } : t))
    );
  }, []);
  const handleSelectSizeMbPreset = useCallback((value: number) => {
    setSizeMbValue(value);
    setSizeMbInput(String(value));
  }, [setSizeMbValue]);
  const handleChangeSizeMbInput = useCallback((raw: string) => {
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
  }, [setSizeMbValue]);
  const handleWheelSizeMb = useCallback(
    (deltaY: number) => {
      const delta = deltaY < 0 ? 1 : -1;
      const next = Math.max(0, Math.min(500, Math.round(sizeMbValue + delta)));
      setSizeMbValue(next);
      setSizeMbInput(String(next));
    },
    [sizeMbValue, setSizeMbValue]
  );
  const handleChangeAllowAutoDownscale = useCallback(
    (checked: boolean) => setAllowAutoDownscale(checked),
    []
  );
  const handleChangeUseCpuTwoPass = useCallback(
    (checked: boolean) => setUseCpuTwoPass(checked),
    []
  );
  const handleCancelExport = useCallback(() => {
    api.cancelExport();
  }, []);
  const handleRevealClip = useCallback(() => {
    api
      .revealClipInExplorer((lastEdit === currentEditRef.current && lastExport?.outputPath) || clip.path)
      .catch((e) => setExportError(`Could not open the folder: ${String(e)}`));
  }, [lastEdit, lastExport?.outputPath, clip.path]);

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
      cutouts,
      zoomOverlays,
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
      cutouts,
      zoomOverlays,
    ]
  );

  const signatureFor = useCallback(
    (target: number | null) =>
      JSON.stringify({
        timeline: state.timeline,
        audioTracks,
        targetMb: target,
        allowAutoDownscale,
        useCpuTwoPass,
        cutouts,
        zoomOverlays,
      }),
    [state.timeline, audioTracks, allowAutoDownscale, useCpuTwoPass, cutouts, zoomOverlays]
  );
  const currentExportSignature = useMemo(() => signatureFor(targetMb), [signatureFor, targetMb]);
  /** What is being shown, whatever the size it is exported in. */
  const currentEdit = useMemo(() => signatureFor(null), [signatureFor]);

  // When reopened right after an in-place save, mark the fresh clip state as already up-to-date
  // so clicking again copies immediately until the user makes another edit.
  const initialSignatureRef = useRef<string>(currentExportSignature);
  const initialSigSetRef = useRef(false);
  const needsBaselineSyncRef = useRef(isPending);
  useEffect(() => {
    if (!needsBaselineSyncRef.current || isPending) return;
    if (Math.abs(state.totalDuration - Math.max(0.1, clip.durationSecs)) >= 0.01) return;
    needsBaselineSyncRef.current = false;
    if (state.history.length === 0) {
      initialSignatureRef.current = currentExportSignature;
    }
  }, [isPending, state.totalDuration, clip.durationSecs, state.history.length, currentExportSignature]);
  useEffect(() => {
    if (mountedWithExportRef.current && initialExportResult && !initialSigSetRef.current) {
      initialSigSetRef.current = true;
      setLastExportSignature(currentExportSignature);
    }
  }, [initialExportResult, currentExportSignature]);

  // Keep audio track list synced when an in-place export finishes and refreshClips() delivers the
  // new clip.id — only resetting signatures/mix if the user hasn't already started editing again.
  const latestPostExportRef = useRef({
    currentExportSignature,
    timeline: state.timeline,
    targetMb,
    allowAutoDownscale,
    useCpuTwoPass,
  });
  latestPostExportRef.current = {
    currentExportSignature,
    timeline: state.timeline,
    targetMb,
    allowAutoDownscale,
    useCpuTwoPass,
  };
  useEffect(() => {
    if (isPending || clip.id === lastSyncedClipIdRef.current) return;
    lastSyncedClipIdRef.current = clip.id;
    if (!pendingPostExportSyncRef.current) return;
    pendingPostExportSyncRef.current = false;

    const snap = latestPostExportRef.current;
    const isStillPristine = snap.currentExportSignature === initialSignatureRef.current;
    if (!isStillPristine) {
      // User already made a new edit while refreshClips() was running — keep their edits intact
      // and only reconcile track count/labels if the export mixed tracks down.
      setAudioTracks((prev) =>
        clip.audioTracks.map((t) => {
          const existing = prev.find((p) => p.trackIndex === t.trackIndex);
          return existing
            ? { ...existing, label: t.label }
            : { trackIndex: t.trackIndex, label: t.label, muted: false, volume: 1.0 };
        })
      );
      setSoloIndices((prev) => prev.filter((idx) => idx < clip.audioTracks.length));
      return;
    }

    const shouldSyncDur =
      clip.durationSecs > 0.1 &&
      Math.abs(clip.durationSecs - snap.timeline.totalDuration) >= 0.01;
    const syncedDur = shouldSyncDur ? clip.durationSecs : snap.timeline.totalDuration;
    if (shouldSyncDur) {
      dispatch({ type: "SYNC_DURATION", totalDuration: clip.durationSecs });
    }
    const syncedTimeline = {
      totalDuration: syncedDur,
      trimStart: 0,
      trimEnd: syncedDur,
      cuts: [],
    };
    const freshTracks = clip.audioTracks.map((t) => ({
      trackIndex: t.trackIndex,
      label: t.label,
      muted: false,
      volume: 1.0,
    }));
    setAudioTracks(freshTracks);
    setSoloIndices([]);
    const freshSig = JSON.stringify({
      timeline: syncedTimeline,
      audioTracks: freshTracks,
      targetMb: snap.targetMb,
      allowAutoDownscale: snap.allowAutoDownscale,
      useCpuTwoPass: snap.useCpuTwoPass,
      cutouts: [],
      zoomOverlays: [],
    });
    initialSignatureRef.current = freshSig;
    setLastExportSignature(freshSig);
  }, [isPending, clip.id, clip.audioTracks]);

  const exportIsUpToDate =
    lastExport !== null &&
    lastDestination === "clipboard" &&
    lastExportSignature === currentExportSignature;

  const getVideoContentRect = () => {
    const box = videoBoxRef.current;
    if (!box) return null;
    const rect = box.getBoundingClientRect();
    const srcAr = (clip.width || 16) / Math.max(1, clip.height || 9);
    const boxAr = rect.width / Math.max(1, rect.height);
    let w = rect.width;
    let h = rect.height;
    let left = rect.left;
    let top = rect.top;
    if (boxAr > srcAr) {
      w = h * srcAr;
      left += (rect.width - w) / 2;
    } else {
      h = w / srcAr;
      top += (rect.height - h) / 2;
    }
    return { left, top, width: Math.max(1, w), height: Math.max(1, h) };
  };

  const {
    drag: overlayDrag,
    draftRect,
    startDraw: startOverlayDraw,
    startMove: startOverlayMove,
    startResize: startOverlayResize,
    cancelDrag: cancelOverlayDrag,
  } = useRegionDrag({
    getContentRect: getVideoContentRect,
    onCommitDraw: (kind, rect) => {
      if (kind === "cutout") {
        setCutouts((prev) => [...prev, rect]);
      } else {
        setZoomOverlays((prev) => [...prev, { src: { ...rect }, dst: magnifiedRect(rect) }]);
      }
    },
    onUpdateRect: (kind, index, rect) => {
      if (kind === "cutout") {
        setCutouts((prev) => prev.map((c, i) => (i === index ? rect : c)));
      } else if (kind === "zoom") {
        setZoomOverlays((prev) => prev.map((z, i) => (i === index ? { ...z, dst: rect } : z)));
      }
    },
    onUpdateZoomCrop: (index, src, dst) => {
      setZoomOverlays((prev) => prev.map((z, i) => (i === index ? { src, dst } : z)));
    },
  });

  // Quietly pre-bake edited clip in the background after the user stops tweaking,
  // so clicking Export & Copy swaps the file atomically and copies to clipboard almost instantly.
  useEffect(() => {
    if (isPending || exporting || exportIsUpToDate || dragState !== null || overlayDrag !== null) return;
    if (currentExportSignature === initialSignatureRef.current) return;
    // Already saved as a file: nothing left to prepare
    if (currentExportSignature === lastExportSignature) return;

    const timer = window.setTimeout(() => {
      api.prebakeExport(exportRequest, currentExportSignature).catch(() => {});
    }, 150);

    return () => window.clearTimeout(timer);
  }, [
    isPending,
    exportRequest,
    currentExportSignature,
    exporting,
    exportIsUpToDate,
    lastExportSignature,
    dragState,
    overlayDrag,
  ]);

  // Clean up any staged pre-bake temp file when leaving the editor. An export in progress may be
  // finishing that very pre-bake, so it must not be cancelled.
  const exportingRef = useRef(false);
  exportingRef.current = exporting;
  useEffect(() => {
    return () => {
      if (!exportingRef.current) api.clearPrebake().catch(() => {});
    };
  }, []);

  useEffect(() => {
    if (!toast) return;
    const timer = window.setTimeout(() => setToast(null), toast.tone === "ok" ? 3000 : 6000);
    return () => window.clearTimeout(timer);
  }, [toast]);
  // "Copied" must never stay on screen next to a cut that was not copied yet
  useEffect(() => {
    setToast((t) => (t?.tone === "ok" && lastEdit !== currentEdit ? null : t));
  }, [currentEdit, lastEdit]);
  const fail = useCallback((message: string) => {
    setExportError(message);
    setToast({ tone: "error", text: message });
  }, []);
  const toastCopied = useCallback(
    (bytes: number) =>
      setToast({ tone: "ok", text: `Copied ${formatDecimalMb(bytes)}. Paste with Ctrl+V` }),
    []
  );

  const runExport = useCallback(async (destination: ExportDestination) => {
    // The ref covers a second key press that arrives before React re-renders
    if (isPending || exportingRef.current) return;
    if (destination === "clipboard" && exportIsUpToDate && lastExport) {
      setExportError(null);
      try {
        await api.copyClipToClipboard(lastExport.outputPath);
        toastCopied(lastExport.bytesWritten);
      } catch (err) {
        fail(String(err));
      }
      return;
    }

    exportingRef.current = true;
    pause();
    setExporting(true);
    setExportingTo(destination);
    setExportProgress(0);
    setExportError(null);
    setToast(null);

    // Only copies are squeezed to fit Discord. Files, and above all a replaced original, keep quality
    const target =
      destination === "clipboard" ? targetMb : sizes.file <= 0 ? null : sizes.file;
    const sigAtStart = signatureFor(target);
    const startedAt = performance.now();

    try {
      const rawRes = await api.exportClip(
        { ...exportRequest, targetMb: target },
        destination,
        sigAtStart
      );
      const res: ExportResult = {
        ...rawRes,
        exportElapsedSecs: (performance.now() - startedAt) / 1000,
      };
      setLastExport(res);
      setLastDestination(destination);
      setLastExportSignature(sigAtStart);
      setLastEdit(currentEdit);
      if (destination === "clipboard" && !res.copyError) {
        toastCopied(res.bytesWritten);
      } else if (destination === "saveAs") {
        setToast({
          tone: "ok",
          text: `Saved ${formatDecimalMb(res.bytesWritten)} to ${res.outputPath.split(/[\\/]/).slice(-2).join("\\")}`,
        });
      }
      // Cleanly reset the editor timeline, cutouts, and zoom overlays to match the newly saved in-place clip
      // without remounting QuickEditor (keeps UI instant and avoids blank-only timeline clamping).
      const replaced = destination === "replace" && isSamePath(res.outputPath, clip.path);
      if (replaced) {
        const freshDur = Math.max(0.1, res.keptDurationSecs);
        const freshTimeline = { totalDuration: freshDur, trimStart: 0, trimEnd: freshDur, cuts: [] };
        const freshTracks = audioTracks.map((t) => ({ ...t, muted: false, volume: 1.0 }));
        dispatch({ type: "RESET_CLIP", totalDuration: freshDur });
        setAudioTracks(freshTracks);
        setSoloIndices([]);
        setCutouts([]);
        setZoomOverlays([]);
        setCroppingZoomIndex(null);
        cancelOverlayDrag();
        setOverlayMode("none");
        pendingPostExportSyncRef.current = true;
        const resetSig = JSON.stringify({
          timeline: freshTimeline,
          audioTracks: freshTracks,
          targetMb,
          allowAutoDownscale,
          useCpuTwoPass,
          cutouts: [],
          zoomOverlays: [],
        });
        initialSignatureRef.current = resetSig;
        setLastExportSignature(resetSig);
        seekTo(0);
      }
      if (res.copyError) {
        fail(`Exported, but not copied: ${res.copyError}`);
      } else if (destination === "replace" && !replaced) {
        fail(
          `The original is in use by another app. Saved as ${res.outputPath.split(/[\\/]/).pop()}`
        );
      } else if (destination === "replace") {
        setToast({ tone: "info", text: "Original replaced" });
      }
      if (destination === "replace") onExportComplete(res);
    } catch (err) {
      // Closing the save dialog is a choice, not a problem
      if (!String(err).includes("Save cancelled")) fail(String(err));
    } finally {
      setExporting(false);
      setExportingTo(null);
    }
  }, [
    isPending,
    fail,
    toastCopied,
    signatureFor,
    currentEdit,
    sizes.file,
    exportIsUpToDate,
    lastExport,
    pause,
    exportRequest,
    clip.path,
    audioTracks,
    targetMb,
    allowAutoDownscale,
    useCpuTwoPass,
    cancelOverlayDrag,
    seekTo,
    onExportComplete,
  ]);

  const handlePrimaryExportOrCopy = useCallback(
    () => runExport(canCopy ? "clipboard" : "saveAs"),
    [runExport, canCopy]
  );
  const handleSaveAs = useCallback(() => runExport("saveAs"), [runExport]);
  const handleReplaceOriginal = useCallback(() => runExport("replace"), [runExport]);

  const toggleOverlayMode = (mode: "zoom" | "cutout") => {
    setCroppingZoomIndex(null);
    setOverlayMode((m) => (m === mode ? "none" : mode));
  };
  keyActionsRef.current = {
    keepAround,
    exportPrimary: handlePrimaryExportOrCopy,
    saveAs: handleSaveAs,
    toggleZoom: () => toggleOverlayMode("zoom"),
    toggleHide: () => toggleOverlayMode("cutout"),
    goTo: (step) => {
      const next = position + step;
      if (position >= 0 && next >= 0 && next < libraryCount) onGoToClip(next);
    },
    deleteClip: () => {
      if (position >= 0) onDeleteClip();
    },
    restoreDeleted: onRestoreDeleted,
  };
  currentEditRef.current = currentEdit;
  const choosingFile = exportingTo === "saveAs" && exportProgress === 0;
  // A result message only makes sense while the cut it describes is on screen
  const shownExport =
    lastDestination === "replace" || lastEdit === currentEdit ? lastExport : null;
  const canSlide = hasBlanks && clipCount === 1;
  const startScrub = (e: React.MouseEvent) => {
    const el = timelineRef.current;
    if (e.button !== 0 || !el) return;
    e.preventDefault();
    e.stopPropagation();
    const wasPlaying = playing;
    if (wasPlaying) pause();
    const rect = el.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
    seekTo(visualToSourceTime(ratio * totalVisualDur, ripple), true);
    setDragState({ kind: "playhead", wasPlaying });
  };

  // Keep the inner video + cutout wrapper sized to the exact object-contain frame bounds
  useEffect(() => {
    const box = videoBoxRef.current;
    if (!box || typeof ResizeObserver === "undefined") return;
    const updateSize = () => {
      const vr = getVideoContentRect();
      if (!vr) return;
      const w = Math.round(vr.width);
      const h = Math.round(vr.height);
      setVideoContentSize((prev) =>
        prev && prev.width === w && prev.height === h ? prev : { width: w, height: h }
      );
    };
    const ro = new ResizeObserver(updateSize);
    ro.observe(box);
    updateSize();
    return () => ro.disconnect();
  }, [clip.width, clip.height, zoomedPreview, configCollapsed]);

  useEffect(() => {
    return () => {
      if (videoReadyRafRef.current !== null) {
        window.cancelAnimationFrame(videoReadyRafRef.current);
      }
    };
  }, []);

  useEffect(() => {
    if (!zoomedPreview && overlayMode === "none") return;
    const onEsc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (croppingZoomIndex !== null) {
          setCroppingZoomIndex(null);
          cancelOverlayDrag();
        } else if (overlayMode !== "none") {
          setOverlayMode("none");
          cancelOverlayDrag();
        } else if (zoomedPreview) {
          setZoomedPreview(false);
        }
      }
    };
    window.addEventListener("keydown", onEsc);
    return () => window.removeEventListener("keydown", onEsc);
  }, [zoomedPreview, overlayMode, croppingZoomIndex, cancelOverlayDrag]);

  return (
    <div
      className="flex h-full flex-col bg-zinc-950 text-zinc-100"
      onMouseDown={(e) => {
        // Clicked buttons must not keep the focus, or Enter would press them again instead of copying
        if ((e.target as HTMLElement).closest("button")) {
          e.preventDefault();
          (document.activeElement as HTMLElement | null)?.blur?.();
        }
      }}
    >
      {/* Header (hidden in zoomed preview mode) */}
      {!zoomedPreview && (
        <EditorHeader
          fileName={clip.fileName}
          width={clip.width}
          height={clip.height}
          fps={clip.fps}
          backHotkey={backHotkey}
          onBack={onBack}
          backDisabled={exporting}
          position={position}
          clipCount={libraryCount}
          onGoToClip={onGoToClip}
          onDeleteClip={onDeleteClip}
        />
      )}

      {/* Main 2-Column Workspace: Preview + Timeline (Left) | Collapsible Config Sidebar (Right) */}
      <div className="flex min-h-0 flex-1 overflow-hidden">
        {/* Left: Video Preview + Compact Filmstrip Timeline Dock */}
        <div className="flex min-w-0 flex-1 flex-col" inert={exporting}>
          {/* Video Preview Canvas (Poster stays solidly underneath until decoded video paints to eliminate 1-frame black flicker) */}
          <div
            onMouseDown={(e) => {
              if (overlayMode === "none" || e.button !== 0) return;
              e.preventDefault();
              startOverlayDraw(overlayMode, e.clientX, e.clientY);
            }}
            className={`relative flex min-h-0 flex-1 items-center justify-center bg-black ${
              zoomedPreview ? "p-0" : "p-3"
            } ${overlayMode !== "none" ? "cursor-crosshair" : ""}`}
          >
            <div
              ref={videoBoxRef}
              className="relative flex h-full w-full items-center justify-center"
            >
              <div
                className="relative"
                style={
                  videoContentSize
                    ? { width: `${videoContentSize.width}px`, height: `${videoContentSize.height}px` }
                    : { width: "100%", height: "100%" }
                }
              >
                {posterUrl && !inBlank && (
                  <img
                    src={posterUrl}
                    alt=""
                    className="pointer-events-none absolute inset-0 h-full w-full object-contain"
                  />
                )}
                {isPending ? (
                  <div className="absolute inset-0 z-10 flex flex-col items-center justify-center gap-2 rounded-chip bg-black text-zinc-300">
                    {pendingError ? (
                      <>
                        <p className="text-xs font-medium text-red-400">Failed to save clip</p>
                        <p className="max-w-sm text-center text-[11px] text-zinc-400">{pendingError}</p>
                      </>
                    ) : (
                      <>
                        <div className="h-5 w-5 animate-spin rounded-full border-2 border-zinc-700 border-t-zinc-200" />
                        <p className="text-xs font-medium text-zinc-300">Saving clip... you can edit now</p>
                      </>
                    )}
                  </div>
                ) : (
                  <video
                    ref={videoRef}
                    src={mediaUrl(clip.path, clip.id)}
                    muted={!useEmbeddedAudio || previewMuted}
                    playsInline
                    onLoadedMetadata={(e) => {
                      const duration = e.currentTarget.duration;
                      if (didApplyInitialTimeRef.current || !Number.isFinite(duration)) return;
                      didApplyInitialTimeRef.current = true;
                      const nearEnd =
                        startNearEnd && duration > START_BEFORE_END_SECS * 1.5
                          ? duration - START_BEFORE_END_SECS
                          : 0;
                      // currentTime is set when the user already moved around while it was saving
                      const startAt = currentTime || initialTime || nearEnd;
                      if (startAt > 0) seekTo(Math.min(startAt, Math.max(0, duration - 0.05)));
                    }}
                    onCanPlay={() => {
                      if (videoReadyRafRef.current !== null) {
                        window.cancelAnimationFrame(videoReadyRafRef.current);
                      }
                      videoReadyRafRef.current = window.requestAnimationFrame(() => {
                        videoReadyRafRef.current = null;
                        setVideoReady(true);
                      });
                      if (!didAutoPlayRef.current) {
                        didAutoPlayRef.current = true;
                        if (!document.hidden && document.hasFocus()) {
                          play();
                        }
                      }
                    }}
                    onClick={() => {
                      if (overlayMode === "none") togglePlay();
                    }}
                    className={`relative z-10 h-full w-full rounded-chip object-contain ${
                      overlayMode !== "none" ? "cursor-crosshair" : "cursor-pointer"
                    } ${videoReady && !inBlank ? "opacity-100" : "opacity-0"}`}
                  />
                )}
                {inBlank && (
                  <div
                    onClick={() => {
                      if (overlayMode === "none") togglePlay();
                    }}
                    className="absolute inset-0 z-10 cursor-pointer bg-black"
                  />
                )}

                <RegionOverlayLayer
                  mode={overlayMode}
                  cutouts={cutouts}
                  zoomOverlays={zoomOverlays}
                  croppingZoomIndex={croppingZoomIndex}
                  draftRect={draftRect}
                  videoRef={videoRef}
                  videoReady={videoReady}
                  posterUrl={posterUrl}
                  inBlank={inBlank}
                  playing={playing}
                  contentSize={videoContentSize}
                  onStartMove={(kind, index, orig, e) =>
                    startOverlayMove(kind, index, orig, e.clientX, e.clientY)
                  }
                  onStartResize={(kind, index, edge, orig, origSrc, targetAspect) =>
                    startOverlayResize(kind, index, edge, orig, origSrc, targetAspect)
                  }
                  onToggleCropZoom={(idx) =>
                    setCroppingZoomIndex((curr) => (curr === idx ? null : idx))
                  }
                  onRemoveCutout={(idx) =>
                    setCutouts((prev) => prev.filter((_, i) => i !== idx))
                  }
                  onRemoveZoom={(idx) => {
                    setCroppingZoomIndex((curr) =>
                      curr === null ? null : curr === idx ? null : curr > idx ? curr - 1 : curr
                    );
                    setZoomOverlays((prev) => prev.filter((_, i) => i !== idx));
                  }}
                />
              </div>
            </div>

            {(exporting || toast) && (
              <div
                role={toast?.tone === "error" ? "alert" : "status"}
                className={`pointer-events-none absolute bottom-4 left-1/2 z-40 max-w-[90%] -translate-x-1/2 rounded-control px-4 py-2 text-center text-sm font-semibold shadow-lg ${
                  exporting || toast?.tone === "info"
                    ? "bg-zinc-800 text-zinc-100"
                    : toast?.tone === "error"
                      ? "bg-red-900 text-red-50"
                      : "bg-emerald-800 text-emerald-50"
                }`}
              >
                {exporting
                  ? choosingFile
                    ? "Choose where to save"
                    : `Exporting ${Math.round(exportProgress * 100)}% (Esc cancels)`
                  : toast?.text}
              </div>
            )}

            {overlayMode !== "none" && (
              <div className="pointer-events-none absolute left-1/2 top-2 z-30 -translate-x-1/2 rounded-chip bg-black/80 px-2 py-1 text-[11px] text-zinc-100">
                {overlayMode === "zoom"
                  ? "Drag over the area to zoom. Esc when done."
                  : "Drag over the area to black out. Esc when done."}
              </div>
            )}

            {/* Bottom-right Zoom / Fill-Window toggle button */}
            <button
              onMouseDown={(e) => e.stopPropagation()}
              onClick={() => setZoomedPreview((z) => !z)}
              title={zoomedPreview ? "Exit full preview (Esc)" : "Full preview"}
              aria-label={zoomedPreview ? "Exit full preview" : "Full preview"}
              className="absolute bottom-2 right-2 z-30 flex h-7 w-7 items-center justify-center rounded-control bg-zinc-900/85 text-zinc-300 shadow transition hover:bg-zinc-800 hover:text-white"
            >
              {zoomedPreview ? <Minimize2 className="h-3.5 w-3.5" /> : <Maximize2 className="h-3.5 w-3.5" />}
            </button>
          </div>

          {/* Compact Timeline & Transport Dock */}
          <EditorTimelineDock
            timelineRef={timelineRef}
            previewVolume={previewVolume}
            previewMuted={previewMuted}
            onTogglePreviewMute={() => setPreviewMuted((m) => !m)}
            onChangePreviewVolume={(next) => {
              setPreviewVolume(next);
              if (next > 0 && previewMuted) setPreviewMuted(false);
            }}
            playing={playing}
            onTogglePlay={togglePlay}
            currentTime={currentTime}
            totalDur={totalDur}
            overlayMode={overlayMode}
            zoomOverlayCount={zoomOverlays.length}
            cutoutCount={cutouts.length}
            hasBlanks={hasBlanks}
            canUndo={state.history.length > 0}
            onToggleZoomMode={() => toggleOverlayMode("zoom")}
            onClearZoomOverlays={() => {
              setCroppingZoomIndex(null);
              setZoomOverlays([]);
            }}
            onToggleCutoutMode={() => toggleOverlayMode("cutout")}
            onClearCutouts={() => setCutouts([])}
            onKeepAround={keepAround}
            waveformPath={waveformPath}
            canSlide={canSlide}
            onStartSlide={(e) => {
              const piece = state.clips.find((c) => c.kind === "clip");
              const el = timelineRef.current;
              if (!piece || !el) return;
              pause();
              slideMovedRef.current = false;
              const rect = el.getBoundingClientRect();
              const clickTime = visualToSourceTime(
                ((e.clientX - rect.left) / Math.max(1, rect.width)) * totalVisualDur,
                ripple
              );
              setDragState({
                kind: "slide",
                startX: e.clientX,
                start: piece.start,
                length: piece.end - piece.start,
                clickTime,
                pxPerSec: Math.max(0.1, rect.width / totalVisualDur),
              });
            }}
            onSplitAtPlayhead={() => dispatch({ type: "SPLIT_AT", time: currentTime })}
            onDeleteAllBlanks={() => {
              allowBlankTargetRef.current = false;
              dispatch({ type: "DELETE_ALL_BLANKS" });
            }}
            onUndo={() => dispatch({ type: "UNDO" })}
            onDeselectOutside={() => {
              // Clicking outside any clip deselects the active clip frame
              autoSelectActiveRef.current = false;
              allowBlankTargetRef.current = false;
              dispatch({ type: "SELECT_CLIP", index: null });
            }}
            onStartRulerScrub={startScrub}
            onStartScrub={startScrub}
            rulerTicks={rulerTicks}
            visualPlayhead={visualPlayhead}
            totalVisualDur={totalVisualDur}
            ripple={ripple}
            selectedIndex={state.selectedIndex}
            clipCount={clipCount}
            filmstripPath={filmstripPath}
            timelineWidthPx={timelineWidthPx}
            trimPreview={trimPreview}
            onSelectSegment={(i, isBlank) => {
              autoSelectActiveRef.current = true;
              allowBlankTargetRef.current = isBlank;
              dispatch({ type: "SELECT_CLIP", index: i });
            }}
            onDeleteSegment={(i, isBlank) => {
              autoSelectActiveRef.current = true;
              if (!isBlank) {
                allowBlankTargetRef.current = false;
              }
              dispatch({ type: "DELETE_CLIP", index: i });
            }}
            onStartTrim={(kind, clipIndex, initialValue, e) => {
              e.stopPropagation();
              pause();
              const el = timelineRef.current;
              const pxPerSec = el ? el.getBoundingClientRect().width / totalVisualDur : 10;
              const { min: minBound, max: maxBound } = getTrimBounds(
                state.clips,
                totalDur,
                clipIndex,
                kind === "trim-start" ? "start" : "end"
              );
              setTrimPreview({ clipIndex, kind, value: initialValue });
              setDragState({
                kind,
                clipIndex,
                startX: e.clientX,
                initialValue,
                minBound,
                maxBound,
                pxPerSec,
              });
            }}
          />
        </div>

        {/* Right: Collapsible & Resizable Config Sidebar (hidden in zoomed preview mode) */}
        {!zoomedPreview && (
          <EditorConfigSidebar
            toolsWidth={toolsWidth}
            configCollapsed={configCollapsed}
            resizingTools={resizingTools}
            onCollapse={handleCollapseConfig}
            onExpand={handleExpandConfig}
            onStartResizeTools={handleStartResizeTools}
            onResetToolsWidth={handleResetToolsWidth}
            plan={plan}
            cutoutCount={cutouts.length}
            zoomOverlayCount={zoomOverlays.length}
            audioTracks={audioTracks}
            soloIndices={soloIndices}
            onUnmuteAllAudio={handleUnmuteAllAudio}
            onToggleAudioMute={handleToggleAudioMute}
            onToggleAudioOnly={handleToggleAudioOnly}
            onChangeAudioVolume={handleChangeAudioVolume}
            sizeMbValue={sizeMbValue}
            sizeMbInput={sizeMbInput}
            onSelectSizeMbPreset={handleSelectSizeMbPreset}
            onChangeSizeMbInput={handleChangeSizeMbInput}
            onCommitSizeMbExpression={commitSizeMbExpression}
            onWheelSizeMb={handleWheelSizeMb}
            allowAutoDownscale={allowAutoDownscale}
            onChangeAllowAutoDownscale={handleChangeAllowAutoDownscale}
            useCpuTwoPass={useCpuTwoPass}
            onChangeUseCpuTwoPass={handleChangeUseCpuTwoPass}
            exporting={exporting}
            choosingFile={choosingFile}
            exportProgress={exportProgress}
            exportError={exportError}
            lastExport={shownExport}
            exportIsUpToDate={exportIsUpToDate}
            isPending={isPending}
            pendingError={pendingError}
            canCopy={canCopy}
            lastDestination={lastDestination}
            onPrimaryExportOrCopy={handlePrimaryExportOrCopy}
            onSaveAs={handleSaveAs}
            onReplaceOriginal={handleReplaceOriginal}
            onCancelExport={handleCancelExport}
            onRevealClip={handleRevealClip}
          />
        )}
      </div>
    </div>
  );
};
