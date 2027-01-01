import React, { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  api,
  type AppSettings,
  type CaptureStatus,
  type ClipInfo,
  type ClipReadyPayload,
  type ExportResult,
  type OpenQuickEditorPayload,
} from "./types/ipc";
import { ClipLibrary, type PendingClip } from "./components/ClipLibrary";
import { QuickEditor } from "./components/QuickEditor";
import { SettingsModal, type HotkeyField } from "./components/SettingsModal";
import { NoticeBanner } from "./components/ui/primitives";
import { COPY_SIZE_KEY, DEFAULT_COPY_MB, MAX_COPY_SECS } from "./utils/copyLimits";
import { formatDecimalMb, isSamePath, isSameVisibleStatus } from "./utils/format";
import { readStoredNumber } from "./utils/storage";
import { evictAudioBlob, prefetchClipAudioPreviews } from "./utils/audioPreviewCache";

export const App: React.FC = () => {
  const [settings, setSettings] = useState<AppSettings | null>(null);
  const [status, setStatus] = useState<CaptureStatus | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // Problems reported by the backend itself (hotkey taken by another app, buffer failed to start)
  const [appNotice, setAppNotice] = useState<string | null>(null);
  const captureActiveRef = useRef(false);
  const showStatus = useCallback((next: CaptureStatus) => {
    captureActiveRef.current = next.state !== "idle";
    setStatus((prev) => (isSameVisibleStatus(prev, next) ? prev : next));
  }, []);
  // For polled statuses: capture that stops without the user asking is an error worth showing
  const applyStatus = useCallback(
    (next: CaptureStatus) => {
      if (captureActiveRef.current && next.state === "idle" && next.lastError) {
        setNotice(`Capture stopped: ${next.lastError}`);
      }
      showStatus(next);
    },
    [showStatus]
  );
  const [clips, setClips] = useState<ClipInfo[]>([]);
  const [pendingClips, setPendingClips] = useState<PendingClip[]>([]);
  const [loading, setLoading] = useState(true);
  const [editingContext, setEditingContext] = useState<{
    editorKey: string;
    clip: ClipInfo;
    isPending?: boolean;
    pendingId?: string | null;
    pendingError?: string | null;
    poster?: string | null;
    initialTime?: number;
    initialExportResult?: ExportResult | null;
    /** Opened right after saving: start near the end, where the moment usually is. */
    startNearEnd?: boolean;
    /** Clip deleted from the editor right before this one opened. */
    deletedName?: string | null;
  } | null>(null);
  const [showSettings, setShowSettings] = useState(false);
  const [settingsField, setSettingsField] = useState<HotkeyField | null>(null);
  const openSettings = (field: HotkeyField | null = null) => {
    setSettingsField(field);
    setShowSettings(true);
  };
  const deletingPathsRef = useRef<Set<string>>(new Set());
  const pendingDeletedIdsRef = useRef<Set<string>>(new Set());
  const pendingDeleteQueuedPathsRef = useRef<Set<string>>(new Set());
  const deletedStackRef = useRef<Array<{ clip: ClipInfo; index: number }>>([]);
  const recycleQueueRef = useRef<Promise<void>>(Promise.resolve());
  const clipsRef = useRef<ClipInfo[]>([]);
  clipsRef.current = clips;
  const editingOpenRef = useRef(false);
  editingOpenRef.current = editingContext !== null;
  const openEditorSeqRef = useRef(0);
  const readyByPendingIdRef = useRef<Map<string, ClipInfo>>(new Map());
  const failedByPendingIdRef = useRef<Map<string, string>>(new Map());

  const refreshSeqRef = useRef(0);
  const refreshClips = useCallback(async () => {
    const seq = ++refreshSeqRef.current;
    setLoading(true);
    try {
      const list = await api.listClips();
      if (refreshSeqRef.current !== seq) return list;
      const visible = list.filter((c) => !deletingPathsRef.current.has(c.path.toLowerCase()));
      setClips(visible);
      if (visible[0]) prefetchClipAudioPreviews(visible[0]);
      return visible;
    } finally {
      if (refreshSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    api.getSettings().then(setSettings).catch(() => {});
    api.getCaptureStatus().then(applyStatus).catch(() => {});
    api.getAppNotice().then(setAppNotice).catch(() => {});
    refreshClips().catch((e) => setNotice(`Could not read the clips folder: ${String(e)}`));

    const poll = setInterval(() => {
      if (document.hidden || editingOpenRef.current) return;
      api.getCaptureStatus().then(applyStatus).catch(() => {});
    }, 1000);

    const onVisibilityChange = () => {
      if (!document.hidden && !editingOpenRef.current) {
        api.getCaptureStatus().then(applyStatus).catch(() => {});
      }
    };
    document.addEventListener("visibilitychange", onVisibilityChange);

    let mounted = true;
    const safeUnlisten = (p: Promise<() => void>) => {
      p.then((fn) => fn()).catch(() => {});
    };

    const enqueueSilentPendingDelete = (pendingId: string, path: string) => {
      if (!path) return;
      const normPath = path.toLowerCase();
      if (pendingDeleteQueuedPathsRef.current.has(normPath)) return;
      pendingDeleteQueuedPathsRef.current.add(normPath);
      deletingPathsRef.current.add(normPath);
      setClips((prev) => prev.filter((c) => c.path.toLowerCase() !== normPath));
      setEditingContext((prev) =>
        prev &&
        ((prev.pendingId && prev.pendingId === pendingId) ||
          prev.clip.path.toLowerCase() === normPath)
          ? null
          : prev
      );
      recycleQueueRef.current = recycleQueueRef.current
        .then(() => api.deleteClipFile(path))
        .catch(() => {})
        .finally(() => {
          deletingPathsRef.current.delete(normPath);
          pendingDeleteQueuedPathsRef.current.delete(normPath);
          refreshClips().catch(() => {});
        });
    };

    const unlistenClipSaving = listen<{ id: string; label: string }>("clip-saving", (event) => {
      const { id, label } = event.payload;
      if (pendingDeletedIdsRef.current.has(id)) return;
      setPendingClips((prev) => {
        if (prev.some((p) => p.id === id)) return prev;
        return [{ id, label: label || "Saving clip...", startedAt: Date.now() }, ...prev];
      });
    });

    const unlistenClipSaved = listen<{ id: string; path: string; clip?: ClipInfo | null }>(
      "clip-saved",
      async (event) => {
        const { id, path, clip } = event.payload;
        setNotice((prev) => (prev?.startsWith("Clip not saved") ? null : prev));
        if (pendingDeletedIdsRef.current.has(id)) {
          setPendingClips((prev) => prev.filter((p) => p.id !== id));
          const targetPath = clip?.path ?? path;
          enqueueSilentPendingDelete(id, targetPath);
          return;
        }
        try {
          if (clip) {
            const norm = clip.path.toLowerCase();
            setClips((prev) => [clip, ...prev.filter((c) => c.path.toLowerCase() !== norm)]);
          } else {
            const list = await api.listClips();
            if (!mounted) return;
            if (pendingDeletedIdsRef.current.has(id)) {
              enqueueSilentPendingDelete(id, path);
              return;
            }
            setClips(list.filter((c) => !deletingPathsRef.current.has(c.path.toLowerCase())));
          }
        } finally {
          if (mounted) {
            setPendingClips((prev) => prev.filter((p) => p.id !== id));
          }
        }
      }
    );

    const unlistenThumbReady = listen<{ id: string; path: string; thumbnailPath: string }>(
      "clip-thumbnail-ready",
      (event) => {
        const { path, thumbnailPath } = event.payload;
        setClips((prev) =>
          prev.map((c) => (c.path === path ? { ...c, thumbnailPath } : c))
        );
      }
    );

    const unlistenClipSaveFailed = listen<{ id: string; error: string }>(
      "clip-save-failed",
      (event) => {
        const { id, error } = event.payload;
        const wasDeleted =
          pendingDeletedIdsRef.current.delete(id) || /deleted while saving/i.test(error);
        const msg = error || "Failed to save clip.";
        failedByPendingIdRef.current.set(id, msg);
        if (failedByPendingIdRef.current.size > 20) {
          const oldest = failedByPendingIdRef.current.keys().next().value;
          if (oldest) failedByPendingIdRef.current.delete(oldest);
        }
        if (!wasDeleted) setNotice(`Clip not saved: ${msg}`);
        setPendingClips((prev) => prev.filter((p) => p.id !== id));
        setEditingContext((prev) =>
          prev && prev.isPending && prev.pendingId === id
            ? { ...prev, pendingError: msg }
            : prev
        );
      }
    );

    const unlistenClipReady = listen<ClipReadyPayload>("clip-ready", async (event) => {
      const { pendingId, path, clip } = event.payload;
      const normPath = path.toLowerCase();
      if (pendingId && pendingDeletedIdsRef.current.has(pendingId)) {
        enqueueSilentPendingDelete(pendingId, clip?.path ?? path);
        pendingDeletedIdsRef.current.delete(pendingId);
        return;
      }
      let resolvedClip = clip ?? null;
      if (resolvedClip) {
        setClips((prev) => [resolvedClip!, ...prev.filter((c) => c.path.toLowerCase() !== normPath)]);
      } else {
        const list = await refreshClips().catch(() => [] as ClipInfo[]);
        resolvedClip = list.find((c) => c.path.toLowerCase() === normPath) ?? null;
      }
      if (resolvedClip) {
        if (pendingId) {
          readyByPendingIdRef.current.set(pendingId, resolvedClip);
          if (readyByPendingIdRef.current.size > 20) {
            const oldest = readyByPendingIdRef.current.keys().next().value;
            if (oldest) readyByPendingIdRef.current.delete(oldest);
          }
        }
        setEditingContext((prev) => {
          if (!prev) return prev;
          const matchesId = Boolean(pendingId && prev.pendingId === pendingId);
          const matchesPath = prev.clip.path.toLowerCase() === normPath;
          if (!matchesId && !matchesPath) return prev;
          if (!prev.isPending && prev.clip.id === resolvedClip!.id) return prev;
          return {
            ...prev,
            clip: resolvedClip!,
            isPending: false,
            pendingError: null,
          };
        });
      }
    });

    const unlistenAppNotice = listen<string | null>("app-notice", (event) => {
      setAppNotice(event.payload);
    });

    const unlistenClips = listen<string>("clips-changed", () => {
      refreshClips().catch(() => {});
    });

    const unlistenOpenEditor = listen<OpenQuickEditorPayload>("open-quick-editor", async (event) => {
      const seq = ++openEditorSeqRef.current;
      const payload = event.payload;
      if (payload.isPending && payload.clip) {
        const pid = payload.pendingId ?? payload.clip.id;
        const alreadyReady = readyByPendingIdRef.current.get(pid);
        if (alreadyReady) {
          const readyPath = alreadyReady.path.toLowerCase();
          setEditingContext((prev) =>
            prev && !prev.isPending && prev.clip.path.toLowerCase() === readyPath
              ? prev
              : {
                  editorKey: pid,
                  clip: alreadyReady,
                  isPending: false,
                  pendingId: pid,
                  pendingError: null,
                  startNearEnd: true,
                }
          );
          return;
        }
        const alreadyFailed = failedByPendingIdRef.current.get(pid) ?? null;
        setEditingContext({
          editorKey: pid,
          clip: payload.clip,
          isPending: true,
          pendingId: pid,
          pendingError: alreadyFailed,
          startNearEnd: true,
        });
        return;
      }
      const normTarget = payload.path.toLowerCase();
      const cached =
        clipsRef.current.find((c) => c.path.toLowerCase() === normTarget) ?? null;
      if (cached) {
        // Already open: keep the editor as it is, remounting would discard the user's edits
        setEditingContext((prev) =>
          prev && !prev.isPending && prev.clip.path.toLowerCase() === normTarget
            ? prev
            : {
                editorKey: cached.id,
                clip: cached,
                isPending: false,
                pendingId: null,
                pendingError: null,
                startNearEnd: true,
              }
        );
        return;
      }
      const list = await refreshClips();
      if (openEditorSeqRef.current !== seq) return;
      const target = list.find((c) => c.path.toLowerCase() === normTarget) ?? list[0];
      if (target) {
        setEditingContext({
          editorKey: target.id,
          clip: target,
          isPending: false,
          pendingId: null,
          pendingError: null,
          startNearEnd: true,
        });
      }
    });

    return () => {
      mounted = false;
      clearInterval(poll);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      safeUnlisten(unlistenClipSaving);
      safeUnlisten(unlistenClipSaved);
      safeUnlisten(unlistenThumbReady);
      safeUnlisten(unlistenClipSaveFailed);
      safeUnlisten(unlistenClipReady);
      safeUnlisten(unlistenAppNotice);
      safeUnlisten(unlistenClips);
      safeUnlisten(unlistenOpenEditor);
    };
  }, [refreshClips, applyStatus]);

  // Ctrl+Z in main Clips library restores the most recently recycled clip
  const restoreLastDeleted = useCallback(
    (onRestored?: (clip: ClipInfo) => void): boolean => {
      const entry = deletedStackRef.current.pop();
      if (!entry) return false;
      const { clip, index } = entry;
      deletingPathsRef.current.delete(clip.path.toLowerCase());
      setClips((prev) => {
        if (prev.some((c) => c.path.toLowerCase() === clip.path.toLowerCase())) return prev;
        const next = [...prev];
        const insertAt = Math.max(0, Math.min(index, next.length));
        next.splice(insertAt, 0, clip);
        return next;
      });
      // Serialize behind any in-flight deleteClipFile so instant Ctrl+Z never overtakes the delete IPC
      recycleQueueRef.current = recycleQueueRef.current
        .then(() => api.restoreClipFile(clip.path))
        .then(() => onRestored?.(clip))
        .catch((e) => {
          // If restore failed (e.g. Recycle Bin emptied externally), resync with disk
          setNotice(`Could not restore clip: ${String(e)}`);
          refreshClips().catch(() => {});
        });
      return true;
    },
    [refreshClips]
  );
  useEffect(() => {
    if (editingContext || showSettings) return;
    const onKeyDown = (e: KeyboardEvent) => {
      const tag = (e.target as HTMLElement | null)?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA") return;
      if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "z") {
        if (restoreLastDeleted()) e.preventDefault();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [editingContext, showSettings, restoreLastDeleted]);

  const hasCaptureBind = Boolean(
    settings?.clipHotkey?.trim() || settings?.manualRecordHotkey?.trim()
  );

  const handleToggleBuffer = async () => {
    if (!hasCaptureBind) {
      openSettings("clipHotkey");
      return;
    }
    if (status?.state === "idle") {
      try {
        showStatus(await api.startBuffering());
        setNotice(null);
      } catch (e) {
        setNotice(`Could not start the buffer: ${String(e)}`);
      }
    } else {
      try {
        showStatus(await api.stopCapture());
      } catch (e) {
        setNotice(`Could not stop the buffer: ${String(e)}`);
      }
    }
  };

  const handleToggleManualRec = async () => {
    try {
      showStatus(await api.toggleManualRecording());
      refreshClips().catch(() => {});
    } catch (e) {
      setNotice(`Recording failed: ${String(e)}`);
    }
  };

  const visibleNotice = notice ?? appNotice;
  const withNotice = (screen: React.ReactNode) => (
    <div className="flex h-full flex-col">
      {visibleNotice && (
        <NoticeBanner
          message={visibleNotice}
          onDismiss={() => (notice ? setNotice(null) : setAppNotice(null))}
        />
      )}
      <div className="min-h-0 flex-1" inert={showSettings}>
        {screen}
      </div>
    </div>
  );

  const deleteClip = (c: ClipInfo) => {
    const norm = c.path.toLowerCase();
    const idx = clipsRef.current.findIndex((item) => item.path.toLowerCase() === norm);
    deletedStackRef.current.push({ clip: c, index: idx >= 0 ? idx : 0 });
    if (deletedStackRef.current.length > 25) {
      deletedStackRef.current.shift();
    }
    deletingPathsRef.current.add(norm);
    for (const trk of c.audioTracks) {
      if (trk.previewPath) evictAudioBlob(trk.previewPath);
    }
    setClips((prev) => prev.filter((item) => item.path.toLowerCase() !== norm));
    recycleQueueRef.current = recycleQueueRef.current
      .then(() => api.deleteClipFile(c.path))
      .then(() => {
        deletingPathsRef.current.delete(norm);
      })
      .catch((e) => {
        setNotice(`Could not delete clip: ${String(e)}`);
        deletingPathsRef.current.delete(norm);
        deletedStackRef.current = deletedStackRef.current.filter(
          (entry) => entry.clip.path.toLowerCase() !== norm
        );
        refreshClips().catch(() => {});
      });
  };

  if (editingContext) {
    const editingPath = editingContext.clip.path.toLowerCase();
    const position = clips.findIndex((c) => c.path.toLowerCase() === editingPath);
    const openClip = (clip: ClipInfo | undefined, deletedName: string | null = null) => {
      if (clip) {
        setEditingContext({
          editorKey: clip.id,
          clip,
          isPending: false,
          pendingId: null,
          pendingError: null,
          deletedName,
        });
      }
    };
    return withNotice(
      <QuickEditor
        key={editingContext.editorKey}
        clip={editingContext.clip}
        isPending={Boolean(editingContext.isPending)}
        pendingError={editingContext.pendingError ?? null}
        backHotkey={settings?.backHotkey ?? "Escape"}
        initialPoster={editingContext.poster ?? null}
        initialTime={editingContext.initialTime ?? 0}
        initialExportResult={editingContext.initialExportResult ?? null}
        startNearEnd={editingContext.startNearEnd ?? false}
        position={position}
        clipCount={clips.length}
        onGoToClip={(index) => openClip(clips[index])}
        deletedName={editingContext.deletedName ?? null}
        onRestoreDeleted={() => restoreLastDeleted((clip) => openClip(clip))}
        onDeleteClip={() => {
          if (position < 0) return;
          const gone = clips[position];
          deleteClip(gone);
          // Keep going through the list: the next older clip, or the previous one at the end
          if (clips.length > 1) {
            openClip(clips[position + 1] ?? clips[position - 1], gone.fileName);
          } else setEditingContext(null);
        }}
        onBack={() => setEditingContext(null)}
        onExportComplete={async (res) => {
          const list = await refreshClips().catch(() => [] as ClipInfo[]);
          const updated = list.find((c) => isSamePath(c.path, res.outputPath));
          if (updated) {
            setEditingContext((prev) =>
              prev && isSamePath(prev.clip.path, updated.path)
                ? {
                    editorKey: prev.editorKey,
                    clip: updated,
                    isPending: false,
                    pendingId: null,
                    pendingError: null,
                    poster: null,
                    initialTime: 0,
                    initialExportResult: res,
                  }
                : prev
            );
          }
        }}
      />
    );
  }

  return (
    <>
      {withNotice(<ClipLibrary
        clips={clips}
        pendingClips={pendingClips}
        loading={loading}
        status={status}
        settings={settings}
        hasCaptureBind={hasCaptureBind}
        onRefresh={() =>
          refreshClips().catch((e) =>
            setNotice(`Could not read the clips folder: ${String(e)}`)
          )
        }
        onEditClip={(clip, preview) => {
          // A notice about the list would cover the editor's own messages
          setNotice(null);
          setEditingContext({
            editorKey: clip.id,
            clip,
            isPending: false,
            pendingId: null,
            pendingError: null,
            poster: preview?.frameDataUrl ?? null,
            initialTime: preview?.timeSecs ?? 0,
          });
        }}
        onCopyClip={(c) => {
          if (c.durationSecs > MAX_COPY_SECS) {
            setNotice(
              `${c.fileName} is over 2 minutes, too long to paste. Open Quick Edit to cut it or save it elsewhere.`
            );
            return Promise.resolve(false);
          }
          return api.copyClipToClipboard(c.path).then(
            () => {
              const limit = readStoredNumber(COPY_SIZE_KEY, DEFAULT_COPY_MB, 0, 500);
              if (limit > 0 && c.sizeBytes > limit * 1_000_000) {
                setNotice(
                  `Copied the whole file (${formatDecimalMb(c.sizeBytes)}), over the ${limit} MB limit. For a copy that fits, open Quick Edit and press Enter.`
                );
              }
              return true;
            },
            (e) => {
              setNotice(`Could not copy clip: ${String(e)}`);
              return false;
            }
          );
        }}
        onDeleteClip={deleteClip}
        onDeletePendingClip={(pending) => {
          pendingDeletedIdsRef.current.add(pending.id);
          setPendingClips((prev) => prev.filter((p) => p.id !== pending.id));
        }}
        onRevealClip={(c) =>
          api
            .revealClipInExplorer(c.path)
            .catch((e) => setNotice(`Could not open the folder: ${String(e)}`))
        }
        onToggleBuffer={handleToggleBuffer}
        onToggleManualRec={handleToggleManualRec}
        onOpenSettings={openSettings}
      />)}

      {showSettings && settings && (
        <SettingsModal
          settings={settings}
          initialField={settingsField}
          onSave={async (next) => {
            const saved = await api.saveSettings(next);
            setSettings(saved);
            const nowBound = Boolean(saved.clipHotkey.trim() || saved.manualRecordHotkey.trim());
            if (!hasCaptureBind && nowBound && saved.bufferOnStartup) {
              // First hotkey: start right away, otherwise it would do nothing until a restart
              try {
                showStatus(await api.startBuffering());
              } catch (e) {
                setNotice(`Could not start the buffer: ${String(e)}`);
              }
            }
            api.getCaptureStatus().then(applyStatus).catch(() => {});
            await refreshClips();
          }}
          onClose={() => setShowSettings(false)}
        />
      )}
    </>
  );
};
