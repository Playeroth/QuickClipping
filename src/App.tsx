import React, { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  api,
  type AppSettings,
  type CaptureStatus,
  type ClipInfo,
  type ExportResult,
} from "./types/ipc";
import { ClipLibrary, type PendingClip } from "./components/ClipLibrary";
import { QuickEditor } from "./components/QuickEditor";
import { SettingsModal } from "./components/SettingsModal";

export const App: React.FC = () => {
  const [settings, setSettings] = useState<AppSettings | null>(null);
  const [status, setStatus] = useState<CaptureStatus | null>(null);
  const [clips, setClips] = useState<ClipInfo[]>([]);
  const [pendingClips, setPendingClips] = useState<PendingClip[]>([]);
  const [loading, setLoading] = useState(false);
  const [editingContext, setEditingContext] = useState<{
    clip: ClipInfo;
    poster?: string | null;
    initialTime?: number;
    initialExportResult?: ExportResult | null;
  } | null>(null);
  const [showSettings, setShowSettings] = useState(false);
  const deletingPathsRef = useRef<Set<string>>(new Set());

  const refreshClips = useCallback(async () => {
    setLoading(true);
    try {
      const list = await api.listClips();
      const visible = list.filter((c) => !deletingPathsRef.current.has(c.path));
      setClips(visible);
      return visible;
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    api.getSettings().then(setSettings).catch(() => {});
    api.getCaptureStatus().then(setStatus).catch(() => {});
    refreshClips().catch(() => {});

    const poll = setInterval(() => {
      if (document.hidden) return;
      api.getCaptureStatus().then(setStatus).catch(() => {});
    }, 1000);

    const onVisibilityChange = () => {
      if (!document.hidden) {
        api.getCaptureStatus().then(setStatus).catch(() => {});
      }
    };
    document.addEventListener("visibilitychange", onVisibilityChange);

    const unlistenClipSaving = listen<{ id: string; label: string }>("clip-saving", (event) => {
      const { id, label } = event.payload;
      setPendingClips((prev) => {
        if (prev.some((p) => p.id === id)) return prev;
        return [{ id, label: label || "Saving clip...", startedAt: Date.now() }, ...prev];
      });
    });

    const unlistenClipSaved = listen<{ id: string; path: string; clip?: ClipInfo | null }>(
      "clip-saved",
      async (event) => {
        const { id, clip } = event.payload;
        try {
          if (clip) {
            setClips((prev) => [clip, ...prev.filter((c) => c.path !== clip.path)]);
          } else {
            const list = await api.listClips();
            setClips(list);
          }
        } finally {
          setPendingClips((prev) => prev.filter((p) => p.id !== id));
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
        const { id } = event.payload;
        setPendingClips((prev) => prev.filter((p) => p.id !== id));
      }
    );

    const unlistenClips = listen<string>("clips-changed", () => {
      refreshClips().catch(() => {});
    });

    const unlistenOpenEditor = listen<string>("open-quick-editor", async (event) => {
      const list = await refreshClips();
      const target = list.find((c) => c.path === event.payload) ?? list[0];
      if (target) setEditingContext({ clip: target });
    });

    return () => {
      clearInterval(poll);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      unlistenClipSaving.then((fn) => fn());
      unlistenClipSaved.then((fn) => fn());
      unlistenThumbReady.then((fn) => fn());
      unlistenClipSaveFailed.then((fn) => fn());
      unlistenClips.then((fn) => fn());
      unlistenOpenEditor.then((fn) => fn());
    };
  }, [refreshClips]);

  const hasCaptureBind = Boolean(
    settings?.clipHotkey?.trim() || settings?.manualRecordHotkey?.trim()
  );

  const handleToggleBuffer = async () => {
    if (!hasCaptureBind) {
      setShowSettings(true);
      return;
    }
    if (status?.state === "idle") {
      try {
        const next = await api.startBuffering();
        setStatus(next);
      } catch {
        setShowSettings(true);
      }
    } else {
      const next = await api.stopCapture();
      setStatus(next);
    }
  };

  const handleToggleManualRec = async () => {
    const next = await api.toggleManualRecording();
    setStatus(next);
    refreshClips().catch(() => {});
  };

  if (editingContext) {
    return (
      <QuickEditor
        key={editingContext.clip.id}
        clip={editingContext.clip}
        backHotkey={settings?.backHotkey ?? "Shift"}
        initialPoster={editingContext.poster ?? null}
        initialTime={editingContext.initialTime ?? 0}
        initialExportResult={editingContext.initialExportResult ?? null}
        onBack={() => setEditingContext(null)}
        onExportComplete={async (res) => {
          const list = await refreshClips().catch(() => [] as ClipInfo[]);
          const updated = list.find((c) => c.path === res.outputPath);
          if (updated) {
            setEditingContext((prev) =>
              prev && prev.clip.path === updated.path
                ? {
                    clip: updated,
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
      <ClipLibrary
        clips={clips}
        pendingClips={pendingClips}
        loading={loading}
        status={status}
        settings={settings}
        hasCaptureBind={hasCaptureBind}
        onRefresh={() => refreshClips().catch(() => {})}
        onEditClip={(clip, preview) =>
          setEditingContext({
            clip,
            poster: preview?.frameDataUrl ?? null,
            initialTime: preview?.timeSecs ?? 0,
          })
        }
        onCopyClip={(c) => api.copyClipToClipboard(c.path).catch(() => {})}
        onDeleteClip={(c) => {
          deletingPathsRef.current.add(c.path);
          setClips((prev) => prev.filter((item) => item.path !== c.path));
          api
            .deleteClipFile(c.path)
            .then(() => {
              deletingPathsRef.current.delete(c.path);
            })
            .catch(() => {
              deletingPathsRef.current.delete(c.path);
              refreshClips().catch(() => {});
            });
        }}
        onRevealClip={(c) => api.revealClipInExplorer(c.path).catch(() => {})}
        onToggleBuffer={handleToggleBuffer}
        onToggleManualRec={handleToggleManualRec}
        onOpenSettings={() => setShowSettings(true)}
      />

      {showSettings && settings && (
        <SettingsModal
          settings={settings}
          onSave={async (next) => {
            const saved = await api.saveSettings(next);
            setSettings(saved);
            api.getCaptureStatus().then(setStatus).catch(() => {});
            await refreshClips();
          }}
          onClose={() => setShowSettings(false)}
        />
      )}
    </>
  );
};
