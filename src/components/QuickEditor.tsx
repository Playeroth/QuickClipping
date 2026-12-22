import React, { useEffect, useMemo, useReducer, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  ArrowLeft,
  Check,
  Copy,
  Crop,
  Eraser,
  FolderOpen,
  Maximize2,
  Minimize2,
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
  type CutoutRect,
  type ExportRequest,
  type ExportResult,
} from "../types/ipc";
import {
  buildRippleLayout,
  createInitialEditorState,
  editorReducer,
  findPlayheadTargetIndex,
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
  isPending?: boolean;
  pendingError?: string | null;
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
  isPending = false,
  pendingError = null,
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
  const [audioPreviewPaths, setAudioPreviewPaths] = useState<string[]>(() => {
    const pre = clip.audioTracks.map((t) => t.previewPath);
    return pre.length > 0 && pre.every((p): p is string => Boolean(p)) ? pre : [];
  });
  const [audioPreviewFailed, setAudioPreviewFailed] = useState(false);
  const [filmstripPath, setFilmstripPath] = useState<string | null>(null);
  const [videoReady, setVideoReady] = useState(false);
  const didAutoPlayRef = useRef(false);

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
  const [timelineWidthPx, setTimelineWidthPx] = useState(800);
  const videoBoxRef = useRef<HTMLDivElement | null>(null);
  const [videoContentSize, setVideoContentSize] = useState<{ width: number; height: number } | null>(null);
  const [zoomedPreview, setZoomedPreview] = useState(false);
  const [cutoutMode, setCutoutMode] = useState(false);
  const [cutouts, setCutouts] = useState<CutoutRect[]>([]);
  const [draftCutout, setDraftCutout] = useState<CutoutRect | null>(null);
  const [cutoutDrag, setCutoutDrag] = useState<
    | { kind: "draw"; startX: number; startY: number }
    | { kind: "move"; index: number; startX: number; startY: number; orig: CutoutRect }
    | {
        kind: "resize";
        index: number;
        edge: "n" | "s" | "e" | "w" | "nw" | "ne" | "sw" | "se";
        orig: CutoutRect;
      }
    | null
  >(null);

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
      hasAudioTracks: clip.audioTracks.length > 0 && !audioPreviewFailed,
      timeline: state.timeline,
      blanks,
      playableStart,
      playableEnd,
      previewVolume,
      previewMuted,
    });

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
      setExportProgress(e.payload);
    });
    return () => {
      unlistenPromise.then((fn) => fn());
    };
  }, []);

  // Backwards hotkey (default Shift) returns to Clips view
  useBackHotkey({ hotkey: backHotkey, onTrigger: onBack });

  // Editor keyboard shortcuts: Space (Play/Pause), W (Split), S (Delete all blanks), Q/E (Trim), D/Del (Delete), Ctrl+Z (Undo)
  const latestKeyStateRef = useRef({
    currentTime,
    clips: state.clips,
    selectedIndex: state.selectedIndex,
  });
  latestKeyStateRef.current = {
    currentTime,
    clips: state.clips,
    selectedIndex: state.selectedIndex,
  };
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.target as HTMLElement)?.tagName === "INPUT") return;
      const { currentTime: curTime, clips: curClips, selectedIndex: curSel } = latestKeyStateRef.current;

      if (e.code === "Space") {
        e.preventDefault();
        togglePlay();
      } else if (e.key.toLowerCase() === "w" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        allowBlankTargetRef.current = false;
        dispatch({ type: "SPLIT_AT", time: curTime });
      } else if (e.key.toLowerCase() === "s" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        allowBlankTargetRef.current = false;
        dispatch({ type: "DELETE_ALL_BLANKS" });
      } else if (e.key.toLowerCase() === "q" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        const clipIdx = curClips.findIndex(
          (c) =>
            curTime >= c.start &&
            curTime <= c.end &&
            (c.kind === "clip" || allowBlankTargetRef.current)
        );
        if (clipIdx >= 0) {
          dispatch({ type: "TRIM_CLIP_START", index: clipIdx, value: curTime });
        }
      } else if (e.key.toLowerCase() === "e" && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        const clipIdx = curClips.findIndex(
          (c) =>
            curTime >= c.start &&
            curTime <= c.end &&
            (c.kind === "clip" || allowBlankTargetRef.current)
        );
        if (clipIdx >= 0) {
          dispatch({ type: "TRIM_CLIP_END", index: clipIdx, value: curTime });
        }
      } else if (e.key.toLowerCase() === "z" && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        dispatch({ type: "UNDO" });
      } else if (
        (e.key === "Delete" ||
          e.key === "Backspace" ||
          (e.key.toLowerCase() === "d" && !e.ctrlKey && !e.metaKey && !e.altKey)) &&
        curSel !== null
      ) {
        const idx = curSel;
        const target = curClips[idx];
        const canDeleteTarget =
          target &&
          (target.kind === "blank" || curClips.filter((c) => c.kind === "clip").length > 1);
        if (canDeleteTarget) {
          e.preventDefault();
          autoSelectActiveRef.current = true;
          if (target.kind === "clip") {
            allowBlankTargetRef.current = false;
          }
          dispatch({ type: "DELETE_CLIP", index: idx });
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [togglePlay]);

  const ripple = useMemo(() => buildRippleLayout(state.clips), [state.clips]);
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
      cutouts,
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
        cutouts,
      }),
    [state.timeline, audioTracks, targetMb, allowAutoDownscale, useCpuTwoPass, cutouts]
  );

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
    if (initialExportResult && !initialSigSetRef.current) {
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
      return;
    }

    const freshTracks = clip.audioTracks.map((t) => ({
      trackIndex: t.trackIndex,
      label: t.label,
      muted: false,
      volume: 1.0,
    }));
    setAudioTracks(freshTracks);
    setSoloIndices([]);
    const freshSig = JSON.stringify({
      timeline: snap.timeline,
      audioTracks: freshTracks,
      targetMb: snap.targetMb,
      allowAutoDownscale: snap.allowAutoDownscale,
      useCpuTwoPass: snap.useCpuTwoPass,
      cutouts: [],
    });
    initialSignatureRef.current = freshSig;
    setLastExportSignature(freshSig);
  }, [isPending, clip.id, clip.audioTracks]);

  const exportIsUpToDate =
    lastExport !== null && lastExportSignature === currentExportSignature;

  // Quietly pre-bake edited clip in the background after the user stops tweaking,
  // so clicking Export & Copy swaps the file atomically and copies to clipboard almost instantly.
  useEffect(() => {
    if (isPending || exporting || exportIsUpToDate || dragState !== null || cutoutDrag !== null) return;
    if (currentExportSignature === initialSignatureRef.current) return;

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
    dragState,
    cutoutDrag,
  ]);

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
      // Cleanly reset the editor timeline and cutouts to match the newly saved in-place clip
      // without remounting QuickEditor (keeps UI instant and avoids blank-only timeline clamping).
      if (res.outputPath === clip.path) {
        const freshDur = Math.max(0.1, res.keptDurationSecs);
        const freshTimeline = { totalDuration: freshDur, trimStart: 0, trimEnd: freshDur, cuts: [] };
        const freshTracks = audioTracks.map((t) => ({ ...t, muted: false, volume: 1.0 }));
        dispatch({ type: "RESET_CLIP", totalDuration: freshDur });
        setAudioTracks(freshTracks);
        setSoloIndices([]);
        setCutouts([]);
        setDraftCutout(null);
        setCutoutDrag(null);
        setCutoutMode(false);
        pendingPostExportSyncRef.current = true;
        const resetSig = JSON.stringify({
          timeline: freshTimeline,
          audioTracks: freshTracks,
          targetMb,
          allowAutoDownscale,
          useCpuTwoPass,
          cutouts: [],
        });
        initialSignatureRef.current = resetSig;
        setLastExportSignature(resetSig);
        seekTo(0);
      }
      onExportComplete(res);
    } catch (err) {
      setExportError(String(err));
    } finally {
      setExporting(false);
    }
  };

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

  // Keep the inner video + cutout wrapper sized to the exact object-contain frame bounds
  useEffect(() => {
    const box = videoBoxRef.current;
    if (!box || typeof ResizeObserver === "undefined") return;
    const updateSize = () => {
      const vr = getVideoContentRect();
      if (vr) setVideoContentSize({ width: Math.round(vr.width), height: Math.round(vr.height) });
    };
    const ro = new ResizeObserver(updateSize);
    ro.observe(box);
    updateSize();
    return () => ro.disconnect();
  }, [clip.width, clip.height, zoomedPreview, configCollapsed, toolsWidth]);

  const snapEdge = (v: number) => (v <= 0.025 ? 0 : v >= 0.975 ? 1 : v);

  // Window-level drag tracking for cutout drawing, moving, and resizing (never gets stuck outside video box)
  useEffect(() => {
    if (!cutoutDrag) return;
    let latest: CutoutRect | null = null;
    const MIN_SIZE = 0.015;
    const onMove = (e: MouseEvent) => {
      const vr = getVideoContentRect();
      if (!vr) return;
      const nx = snapEdge(Math.max(0, Math.min(1, (e.clientX - vr.left) / vr.width)));
      const ny = snapEdge(Math.max(0, Math.min(1, (e.clientY - vr.top) / vr.height)));

      if (cutoutDrag.kind === "draw") {
        latest = {
          x: Math.min(cutoutDrag.startX, nx),
          y: Math.min(cutoutDrag.startY, ny),
          w: Math.abs(nx - cutoutDrag.startX),
          h: Math.abs(ny - cutoutDrag.startY),
        };
        setDraftCutout(latest);
      } else if (cutoutDrag.kind === "move") {
        const rawX = (e.clientX - vr.left) / vr.width;
        const rawY = (e.clientY - vr.top) / vr.height;
        const dx = rawX - cutoutDrag.startX;
        const dy = rawY - cutoutDrag.startY;
        const maxX = Math.max(0, 1 - cutoutDrag.orig.w);
        const maxY = Math.max(0, 1 - cutoutDrag.orig.h);
        let x = Math.max(0, Math.min(maxX, cutoutDrag.orig.x + dx));
        let y = Math.max(0, Math.min(maxY, cutoutDrag.orig.y + dy));
        if (x <= 0.025) x = 0;
        else if (x + cutoutDrag.orig.w >= 0.975) x = maxX;
        if (y <= 0.025) y = 0;
        else if (y + cutoutDrag.orig.h >= 0.975) y = maxY;
        const moved: CutoutRect = { x, y, w: cutoutDrag.orig.w, h: cutoutDrag.orig.h };
        setCutouts((prev) => prev.map((c, i) => (i === cutoutDrag.index ? moved : c)));
      } else {
        const { orig, edge } = cutoutDrag;
        let left = orig.x;
        let top = orig.y;
        let right = orig.x + orig.w;
        let bottom = orig.y + orig.h;
        if (edge.includes("w")) left = Math.min(right - MIN_SIZE, nx);
        if (edge.includes("e")) right = Math.max(left + MIN_SIZE, nx);
        if (edge.includes("n")) top = Math.min(bottom - MIN_SIZE, ny);
        if (edge.includes("s")) bottom = Math.max(top + MIN_SIZE, ny);
        const resized: CutoutRect = { x: left, y: top, w: right - left, h: bottom - top };
        setCutouts((prev) => prev.map((c, i) => (i === cutoutDrag.index ? resized : c)));
      }
    };
    const onUp = () => {
      if (cutoutDrag.kind === "draw" && latest && latest.w >= MIN_SIZE && latest.h >= MIN_SIZE) {
        const finalized = latest;
        setCutouts((prev) => [...prev, finalized]);
      }
      setDraftCutout(null);
      setCutoutDrag(null);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    window.addEventListener("blur", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      window.removeEventListener("blur", onUp);
    };
  }, [cutoutDrag, clip.width, clip.height]);

  const isFullSideCutout = (c: CutoutRect) => {
    const x1 = c.x + c.w;
    const y1 = c.y + c.h;
    const fullH = c.y <= 0.03 && y1 >= 0.97;
    const fullW = c.x <= 0.03 && x1 >= 0.97;
    return (
      (fullH && ((c.x <= 0.03 && x1 < 0.95) || (x1 >= 0.97 && c.x > 0.05))) ||
      (fullW && ((c.y <= 0.03 && y1 < 0.95) || (y1 >= 0.97 && c.y > 0.05)))
    );
  };

  useEffect(() => {
    if (!zoomedPreview && !cutoutMode) return;
    const onEsc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (cutoutMode) {
          setCutoutMode(false);
          setDraftCutout(null);
          setCutoutDrag(null);
        } else if (zoomedPreview) {
          setZoomedPreview(false);
        }
      }
    };
    window.addEventListener("keydown", onEsc);
    return () => window.removeEventListener("keydown", onEsc);
  }, [zoomedPreview, cutoutMode]);

  return (
    <div className="flex h-full flex-col bg-zinc-950 text-zinc-100">
      {/* Header (hidden in zoomed preview mode) */}
      {!zoomedPreview && (
      <header className="flex shrink-0 items-center justify-between border-b border-zinc-800 bg-zinc-900/90 px-4 py-2">
        <div className="flex items-center gap-3 min-w-0">
          <button
            onClick={onBack}
            className={cx(ui.button.secondary, "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium")}
            title={backHotkey ? `Clips (${backHotkey})` : "Clips"}
          >
            <ArrowLeft className="h-3.5 w-3.5" />
            Clips
          </button>
          <div className="min-w-0">
            <h2 className="truncate text-sm font-semibold text-zinc-100">{clip.fileName}</h2>
            <p className="text-[11px] text-zinc-400">
              {clip.width}×{clip.height} @ {Math.round(clip.fps)}fps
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
      )}

      {/* Main 2-Column Workspace: Preview + Timeline (Left) | Collapsible Config Sidebar (Right) */}
      <div className="flex min-h-0 flex-1 overflow-hidden">
        {/* Left: Video Preview + Compact Filmstrip Timeline Dock */}
        <div className="flex min-w-0 flex-1 flex-col">
          {/* Video Preview Canvas (Poster stays solidly underneath until decoded video paints to eliminate 1-frame black flicker) */}
          <div
            onMouseDown={(e) => {
              if (!cutoutMode || e.button !== 0) return;
              const vr = getVideoContentRect();
              if (!vr) return;
              e.preventDefault();
              const nx = snapEdge(Math.max(0, Math.min(1, (e.clientX - vr.left) / vr.width)));
              const ny = snapEdge(Math.max(0, Math.min(1, (e.clientY - vr.top) / vr.height)));
              setCutoutDrag({ kind: "draw", startX: nx, startY: ny });
              setDraftCutout({ x: nx, y: ny, w: 0, h: 0 });
            }}
            className={`relative flex min-h-0 flex-1 items-center justify-center bg-black ${
              zoomedPreview ? "p-0" : "p-3"
            } ${cutoutMode ? "cursor-crosshair" : ""}`}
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
                        <p className="max-w-sm text-center text-[11px] text-zinc-500">{pendingError}</p>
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
                      if (initialTime > 0 && Number.isFinite(e.currentTarget.duration)) {
                        const clamped = Math.min(initialTime, Math.max(0, e.currentTarget.duration - 0.05));
                        seekTo(clamped);
                      }
                    }}
                    onCanPlay={() => {
                      window.requestAnimationFrame(() => setVideoReady(true));
                      if (!didAutoPlayRef.current) {
                        didAutoPlayRef.current = true;
                        play();
                      }
                    }}
                    onClick={() => {
                      if (!cutoutMode) togglePlay();
                    }}
                    className={`relative z-10 h-full w-full rounded-chip object-contain ${
                      cutoutMode ? "cursor-crosshair" : "cursor-pointer"
                    } ${videoReady && !inBlank ? "opacity-100" : "opacity-0"}`}
                  />
                )}
                {inBlank && (
                  <div
                    onClick={() => {
                      if (!cutoutMode) togglePlay();
                    }}
                    className="absolute inset-0 z-10 cursor-pointer bg-black"
                  />
                )}

                {/* Live Cutout Overlays (black boxes + move/resize handles + auto-crop indicators) */}
                {cutouts.map((c, idx) => {
                  const autoCrop = isFullSideCutout(c);
                  const startResize = (
                    edge: "n" | "s" | "e" | "w" | "nw" | "ne" | "sw" | "se"
                  ) => (e: React.MouseEvent) => {
                    if (e.button !== 0) return;
                    e.stopPropagation();
                    e.preventDefault();
                    setCutoutDrag({ kind: "resize", index: idx, edge, orig: { ...c } });
                  };
                  return (
                    <div
                      key={idx}
                      onMouseDown={(e) => {
                        if (!cutoutMode || e.button !== 0) return;
                        const vr = getVideoContentRect();
                        if (!vr) return;
                        e.stopPropagation();
                        e.preventDefault();
                        setCutoutDrag({
                          kind: "move",
                          index: idx,
                          startX: (e.clientX - vr.left) / vr.width,
                          startY: (e.clientY - vr.top) / vr.height,
                          orig: { ...c },
                        });
                      }}
                      style={{
                        left: `${c.x * 100}%`,
                        top: `${c.y * 100}%`,
                        width: `${c.w * 100}%`,
                        height: `${c.h * 100}%`,
                      }}
                      className={`group/cutout absolute z-20 bg-black ${
                        cutoutMode
                          ? "cursor-move border border-dashed border-zinc-400/80 hover:border-white"
                          : "pointer-events-none"
                      }`}
                    >
                      {cutoutMode && (
                        <>
                          {/* Edge & corner resize handles */}
                          <div onMouseDown={startResize("n")} className="absolute -top-1.5 left-1.5 right-1.5 h-3 cursor-ns-resize" />
                          <div onMouseDown={startResize("s")} className="absolute -bottom-1.5 left-1.5 right-1.5 h-3 cursor-ns-resize" />
                          <div onMouseDown={startResize("w")} className="absolute -left-1.5 bottom-1.5 top-1.5 w-3 cursor-ew-resize" />
                          <div onMouseDown={startResize("e")} className="absolute -right-1.5 bottom-1.5 top-1.5 w-3 cursor-ew-resize" />
                          <div onMouseDown={startResize("nw")} className="absolute -left-2 -top-2 h-4 w-4 cursor-nwse-resize" />
                          <div onMouseDown={startResize("ne")} className="absolute -right-2 -top-2 h-4 w-4 cursor-nesw-resize" />
                          <div onMouseDown={startResize("sw")} className="absolute -bottom-2 -left-2 h-4 w-4 cursor-nesw-resize" />
                          <div onMouseDown={startResize("se")} className="absolute -bottom-2 -right-2 h-4 w-4 cursor-nwse-resize" />
                          {autoCrop && (
                            <span className="pointer-events-none absolute left-1 top-1 rounded-[2px] bg-zinc-800/90 px-1 py-0.5 text-[9px] font-medium text-zinc-200">
                              Auto-Crop
                            </span>
                          )}
                          <button
                            onMouseDown={(e) => e.stopPropagation()}
                            onClick={(e) => {
                              e.stopPropagation();
                              setCutouts((prev) => prev.filter((_, i) => i !== idx));
                            }}
                            title="Remove cutout"
                            className="absolute right-1 top-1 z-10 flex h-5 w-5 items-center justify-center rounded-[2px] bg-zinc-800/90 text-zinc-200 hover:bg-red-700 hover:text-white"
                          >
                            <X className="h-3 w-3" />
                          </button>
                        </>
                      )}
                    </div>
                  );
                })}
                {draftCutout && draftCutout.w > 0 && draftCutout.h > 0 && (
                  <div
                    style={{
                      left: `${draftCutout.x * 100}%`,
                      top: `${draftCutout.y * 100}%`,
                      width: `${draftCutout.w * 100}%`,
                      height: `${draftCutout.h * 100}%`,
                    }}
                    className="pointer-events-none absolute z-30 border border-dashed border-white bg-black/75"
                  />
                )}
              </div>
            </div>

            {/* Bottom-right Zoom / Fill-Window toggle button */}
            <button
              onMouseDown={(e) => e.stopPropagation()}
              onClick={() => setZoomedPreview((z) => !z)}
              title={zoomedPreview ? "Exit Zoom (Esc)" : "Zoom Preview"}
              className="absolute bottom-2 right-2 z-30 flex h-7 w-7 items-center justify-center rounded-control bg-zinc-900/85 text-zinc-300 shadow transition hover:bg-zinc-800 hover:text-white"
            >
              {zoomedPreview ? <Minimize2 className="h-3.5 w-3.5" /> : <Maximize2 className="h-3.5 w-3.5" />}
            </button>
          </div>

          {/* Compact Timeline & Transport Dock */}
          <div className="flex shrink-0 flex-col border-t border-zinc-800 bg-zinc-900/95">
        {/* Playback & Cut Toolbar (framed with bottom border to mark the top boundary of the playback ruler) */}
        <div className={cx("grid grid-cols-3 items-center gap-3", ui.card.toolbar)}>
          <div
            className="flex items-center gap-2"
            title="Editor Preview Volume"
          >
            <button
              onClick={() => setPreviewMuted((m) => !m)}
              className={cx(
                "flex h-7 w-7 shrink-0 items-center justify-center rounded-control transition",
                previewMuted || previewVolume === 0
                  ? "bg-red-950/70 text-red-400 hover:bg-red-900/60"
                  : "bg-zinc-800 text-zinc-300 hover:bg-zinc-700"
              )}
              title={previewMuted ? "Unmute" : "Mute"}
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
              max={5}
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
              title="Space"
            >
              {playing ? <Pause className="h-4 w-4" /> : <Play className="h-4 w-4" />}
            </button>
            <span className="font-mono text-xs text-zinc-200">
              {formatTime(currentTime)} <span className="text-zinc-500">/ {formatTime(totalDur)}</span>
            </span>
          </div>

          <div className="flex items-center justify-end gap-1.5">
            <button
              onClick={() => setCutoutMode((m) => !m)}
              className={cx(
                cutoutMode ? ui.button.primary : ui.button.secondary,
                "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium"
              )}
              title="Cutout Area"
            >
              <Crop className="h-3.5 w-3.5" />
              Cutout{cutouts.length > 0 ? ` (${cutouts.length})` : ""}
            </button>
            {cutouts.length > 0 && (
              <button
                onClick={() => setCutouts([])}
                className={cx(ui.button.secondary, "px-2 py-1.5 text-xs text-zinc-400 hover:text-zinc-100")}
                title="Clear Cutouts"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            )}
            <button
              onClick={() => dispatch({ type: "SPLIT_AT", time: currentTime })}
              className={cx(ui.button.secondary, "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium")}
              title="W"
            >
              <Scissors className="h-3.5 w-3.5 text-zinc-300" />
              Split
            </button>
            {hasBlanks && (
              <button
                onClick={() => {
                  allowBlankTargetRef.current = false;
                  dispatch({ type: "DELETE_ALL_BLANKS" });
                }}
                className={cx(ui.button.secondary, "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium")}
                title="S"
              >
                <Eraser className="h-3.5 w-3.5 text-zinc-300" />
                Clear Blanks
              </button>
            )}
            <button
              onClick={() => dispatch({ type: "UNDO" })}
              disabled={state.history.length === 0}
              className={cx(ui.button.secondary, "flex items-center gap-1 px-2.5 py-1.5 text-xs")}
              title="Ctrl+Z"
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
            allowBlankTargetRef.current = false;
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
              title="Scrub"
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
                const widthPct = ((seg.visualEnd - seg.visualStart) / totalVisualDur) * 100;
                const segDur = Math.max(0.01, seg.range.end - seg.range.start);
                const isSelected = state.selectedIndex === i;
                const isBlank = seg.kind === "blank";
                const canDelete = isBlank || clipCount > 1;
                const deleteSegment = () => {
                  if (!canDelete) return;
                  autoSelectActiveRef.current = true;
                  if (!isBlank) {
                    allowBlankTargetRef.current = false;
                  }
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
                const effRangeStart =
                  isTrimmingThis && trimPreview.kind === "trim-start"
                    ? Math.min(seg.range.start, trimPreview.value)
                    : seg.range.start;
                const effRangeEnd =
                  isTrimmingThis && trimPreview.kind === "trim-end"
                    ? Math.max(seg.range.end, trimPreview.value)
                    : seg.range.end;
                const effSegDur = Math.max(0.01, effRangeEnd - effRangeStart);
                const rawLeftPct = ((seg.visualStart - (seg.range.start - effRangeStart)) / totalVisualDur) * 100;
                const effLeftPct = Math.max(0, Math.min(100, rawLeftPct));
                const rawRightPct = rawLeftPct + (effSegDur / totalVisualDur) * 100;
                const effWidthPct = Math.max(0, Math.min(100, rawRightPct) - effLeftPct);
                const leftInsetPct =
                  isTrimmingThis && trimPreview.kind === "trim-start"
                    ? Math.max(0, Math.min(100, ((trimPreview.value - effRangeStart) / effSegDur) * 100))
                    : 0;
                const rightInsetPct =
                  isTrimmingThis && trimPreview.kind === "trim-end"
                    ? Math.max(0, Math.min(100, ((effRangeEnd - trimPreview.value) / effSegDur) * 100))
                    : 0;
                const previewDur = isTrimmingThis
                  ? trimPreview.kind === "trim-start"
                    ? Math.max(0.1, seg.range.end - trimPreview.value)
                    : Math.max(0.1, trimPreview.value - seg.range.start)
                  : segDur;
                const previewDelta = previewDur - segDur;
                const segWidthPx = Math.max(16, (effWidthPct / 100) * timelineWidthPx);
                const tileCount = Math.max(1, Math.ceil(segWidthPx / 85));

                return (
                  <div
                    key={`${seg.kind}-${seg.range.start.toFixed(3)}-${seg.range.end.toFixed(3)}-${i}`}
                    onMouseDown={(e) => {
                      e.stopPropagation();
                      autoSelectActiveRef.current = true;
                      allowBlankTargetRef.current = isBlank;
                      dispatch({ type: "SELECT_CLIP", index: i });
                    }}
                    onDoubleClick={(e) => {
                      e.stopPropagation();
                      if (isSelected) deleteSegment();
                    }}
                    style={{
                      left: `calc(${effLeftPct}% + ${i > 0 ? 1 : 0}px)`,
                      width: `calc(${effWidthPct}% - ${ripple.keptSegments.length > 1 ? 2 : 0}px)`,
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
                        <div
                          className={`pointer-events-none flex h-full w-full overflow-hidden transition ${
                            isSelected
                              ? "brightness-100"
                              : "brightness-75 group-hover:brightness-95"
                          }`}
                        >
                          {Array.from({ length: tileCount }).map((_, ti) => {
                            const sampleT =
                              effRangeStart + ((ti + 0.5) / tileCount) * effSegDur;
                            const frameIdx = Math.max(
                              0,
                              Math.min(19, Math.floor((sampleT / totalDur) * 20))
                            );
                            return (
                              <div
                                key={ti}
                                className="h-full shrink-0 bg-no-repeat"
                                style={{
                                  width: `${100 / tileCount}%`,
                                  backgroundImage: `url("${mediaUrl(filmstripPath)}")`,
                                  backgroundSize: "2000% 100%",
                                  backgroundPosition: `${(frameIdx / 19) * 100}% 0%`,
                                }}
                              />
                            );
                          })}
                        </div>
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
                          title={isBlank ? "Delete Blank (D)" : "Delete (D)"}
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
                          title="Trim Start"
                        >
                          <div className="h-5 w-1 rounded-[1px] bg-zinc-900/75" />
                        </div>
                        <div
                          onMouseDown={(e) => startTrim("trim-end", e)}
                          style={{ right: `${rightInsetPct}%` }}
                          className="absolute -inset-y-[3px] z-30 flex w-3.5 translate-x-full cursor-ew-resize items-center justify-center rounded-r-[3px] bg-zinc-200 shadow-lg hover:bg-white"
                          title="Trim End"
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

        {/* Right: Collapsible & Resizable Config Sidebar (hidden in zoomed preview mode) */}
        {!zoomedPreview && (configCollapsed ? (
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
                          title="Unmute All"
                        >
                          All On
                        </button>
                      )}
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
                      "mx-auto flex w-36 items-center justify-between gap-1.5 rounded-control border px-2.5 py-1 transition",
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
                      placeholder="0"
                      title="Target MB (0 = Original, mousewheel or math)"
                      className="w-full bg-transparent text-center font-mono text-xs text-zinc-100 placeholder-zinc-500 outline-none"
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
                      disabled={isPending}
                      className={cx(
                        "flex w-full items-center justify-center gap-1.5 py-2 text-xs font-semibold disabled:cursor-not-allowed disabled:opacity-60",
                        exportIsUpToDate ? ui.button.success : ui.button.primary
                      )}
                    >
                      <Copy className="h-3.5 w-3.5" />
                      {isPending
                        ? pendingError
                          ? "Save Failed"
                          : "Saving clip..."
                        : exportIsUpToDate
                          ? "Copy Export"
                          : "Export & Copy"}
                    </button>
                    <button
                      onClick={() => api.revealClipInExplorer(lastExport?.outputPath ?? clip.path)}
                      disabled={isPending}
                      className={cx(
                        ui.button.secondary,
                        "flex w-full items-center justify-center gap-1.5 py-1.5 text-xs font-medium disabled:cursor-not-allowed disabled:opacity-50"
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
        ))}
      </div>
    </div>
  );
};
