import React, { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { FolderOpen, Save, X } from "lucide-react";
import { api, type AppSettings, type AudioDeviceInfo, type CaptureSource, type MonitorInfo, type VideoQuality } from "../types/ipc";
import {
  changeCaptureFormat,
  estimateBufferMb,
  estimateVideoLoad,
  formatClipLength,
  formatRam,
  VIDEO_QUALITIES,
  recordedMonitors,
} from "../utils/captureQuality";
import { useBackHotkey } from "../hooks/useBackHotkey";
import { cx, ui } from "../styles/ui";
import { SectionCard } from "./ui/primitives";

declare const __APP_VERSION__: string;

interface SettingsModalProps {
  settings: AppSettings;
  /** Hotkey that starts listening as soon as the dialog opens. */
  initialField?: HotkeyField | null;
  onSave: (next: AppSettings) => Promise<void>;
  onClose: () => void;
}

export type HotkeyField = "clipHotkey" | "quickEditHotkey" | "manualRecordHotkey" | "backHotkey";

export const SettingsModal: React.FC<SettingsModalProps> = ({
  settings,
  initialField = null,
  onSave,
  onClose,
}) => {
  const [draft, setDraft] = useState<AppSettings>(settings);
  const [mics, setMics] = useState<AudioDeviceInfo[]>([]);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);
  const [saving, setSaving] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [recordingField, setRecordingField] = useState<HotkeyField | null>(initialField);
  const [capturedPreview, setCapturedPreview] = useState<string>("");

  useEffect(() => {
    api.listAudioDevices().then(setMics).catch(() => {});
  }, []);

  // Monitors can be plugged in while Settings is open
  useEffect(() => {
    const load = () => api.listMonitors().then(setMonitors).catch(() => {});
    load();
    window.addEventListener("focus", load);
    return () => window.removeEventListener("focus", load);
  }, []);

  // Native Win32 GetAsyncKeyState capture while recording a hotkey so WebView2 browser
  // accelerators (Alt+F, Alt+E, Ctrl+W, F5, etc.) can never swallow the second key.
  useEffect(() => {
    if (recordingField === null) return;
    const field = recordingField;
    let active = true;
    setCapturedPreview("");

    const unlistenUpdate = listen<{ preview: string }>("hotkey-capture-update", (event) => {
      if (!active) return;
      setCapturedPreview(event.payload.preview);
    });

    const unlistenDone = listen<{ value: string | null; cancelled: boolean }>(
      "hotkey-capture-done",
      (event) => {
        if (!active) return;
        const { value, cancelled } = event.payload;
        if (!cancelled && value !== null) {
          setDraft((d) => ({ ...d, [field]: value }));
        }
        setCapturedPreview("");
        setRecordingField(null);
      }
    );

    // Suppress WebView2 default key actions while native capture is active
    const suppressKey = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
    };

    const onMouseDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest(`[data-hotkey-field="${field}"]`)) return;
      setCapturedPreview("");
      setRecordingField(null);
    };

    window.addEventListener("keydown", suppressKey, true);
    window.addEventListener("keyup", suppressKey, true);
    window.addEventListener("mousedown", onMouseDown, true);

    api.startHotkeyCapture(field === "backHotkey").catch((err) => {
      if (!active) return;
      setRecordingField(null);
      setErrorMsg(String(err));
    });

    return () => {
      active = false;
      window.removeEventListener("keydown", suppressKey, true);
      window.removeEventListener("keyup", suppressKey, true);
      window.removeEventListener("mousedown", onMouseDown, true);
      unlistenUpdate.then((fn) => fn()).catch(() => {});
      unlistenDone.then((fn) => fn()).catch(() => {});
      api.stopHotkeyCapture().catch(() => {});
    };
  }, [recordingField]);

  // Support Backwards hotkey (default Escape) to close Settings when not typing or recording a bind
  useBackHotkey({
    hotkey: draft.backHotkey,
    onTrigger: onClose,
    enabled: recordingField === null,
    allowEscape: true,
  });

  const [totalRamMb, setTotalRamMb] = useState(0);
  useEffect(() => {
    api.getTotalRamMb().then(setTotalRamMb).catch(() => {});
  }, []);
  const bufferMb = estimateBufferMb(draft, estimateVideoLoad(recordedMonitors(draft, monitors)));
  const sourceValue =
    draft.captureSource === "monitor"
      ? `monitor:${draft.captureMonitor ?? monitors[0]?.id ?? ""}`
      : draft.captureSource;
  const isMonitorMissing =
    draft.captureSource === "monitor" && !monitors.some((m) => `monitor:${m.id}` === sourceValue);
  const sourceHelp: Record<CaptureSource, string> = {
    game: "Finds your game by itself. Your desktop and other windows never show up in clips.",
    monitor: isMonitorMissing
      ? "This monitor is not connected. Nothing is recorded until it is back."
      : "Records everything on this monitor, including other windows and notifications.",
    allTogether: "Records every monitor side by side, arranged as in Windows, in a single wide clip.",
    allSeparate: "Each save makes one clip per monitor, with the same sound. Uses more memory.",
  };
  const isHeavy = totalRamMb > 0 && bufferMb > totalRamMb / 2;

  const renderHotkeyRecorder = (field: HotkeyField, label: string) => {
    const val = draft[field];
    const isRecording = recordingField === field;
    const isEmpty = val.trim() === "";
    const displayValue = isRecording ? capturedPreview || "Press keys..." : val;

    return (
      <div data-hotkey-field={field} className="relative flex w-52 items-center">
        <button
          type="button"
          onClick={() => setRecordingField(isRecording ? null : field)}
          aria-label={`${label} hotkey: ${val || "not set"}`}
          title="Click and press your key combination (Backspace to clear, Esc to cancel)"
          className={cx(
            "w-full cursor-pointer rounded-control border py-1.5 pl-2.5 pr-9 text-left font-mono text-xs outline-none transition",
            isRecording
              ? "border-zinc-200 bg-accent text-white"
              : isEmpty
                ? cx(
                    "border-zinc-700 bg-zinc-900 hover:border-zinc-500",
                    field === "clipHotkey" ? "text-red-400" : "text-zinc-400"
                  )
                : "border-zinc-700 bg-zinc-900 text-zinc-100 hover:border-zinc-500"
          )}
        >
          {displayValue || "Click to set"}
        </button>
        {!isEmpty && !isRecording && (
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setDraft((d) => ({ ...d, [field]: "" }));
            }}
            title="Clear hotkey"
            aria-label={`Clear ${label} hotkey`}
            className="absolute right-1 flex h-6 w-6 items-center justify-center rounded-chip text-zinc-400 hover:bg-zinc-800 hover:text-zinc-200"
          >
            <X className="h-3 w-3" />
          </button>
        )}
      </div>
    );
  };

  const pickFolder = async () => {
    setErrorMsg(null);
    try {
      const selected = await open({ directory: true, multiple: false, defaultPath: draft.clipFolder });
      if (typeof selected === "string" && selected.length > 0) {
        setDraft((d) => ({ ...d, clipFolder: selected }));
      }
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleSave = async () => {
    setSaving(true);
    setErrorMsg(null);
    try {
      const clampedBitrate = Number.isFinite(draft.bitrateKbps)
        ? Math.min(50000, Math.max(2000, Math.round(draft.bitrateKbps)))
        : 8000;
      await onSave({ ...draft, bitrateKbps: clampedBitrate });
      onClose();
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className={ui.modal.backdrop}>
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="settings-title"
        className={ui.modal.shell}
      >
        <div className="flex items-center justify-between border-b border-zinc-800 px-5 py-3">
          <h2 id="settings-title" className="text-sm font-semibold text-zinc-100">QuickClipping Settings</h2>
          <button onClick={onClose} className={ui.button.iconGhost} aria-label="Close settings">
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="flex-1 space-y-3.5 overflow-y-auto px-5 py-4 text-xs">
          {errorMsg && (
            <div className="rounded-control border border-red-700/60 bg-red-950/60 px-3 py-2 text-[11px] text-red-200">
              {errorMsg}
            </div>
          )}
          {/* Hotkeys come first: nothing records until one is set */}
          <SectionCard title="Hotkeys" className="space-y-3">
            <div className="flex items-center justify-between gap-4">
              <span className="font-medium text-zinc-300">Save Clip</span>
              {renderHotkeyRecorder("clipHotkey", "Save Clip")}
            </div>
            <div className="flex items-center justify-between gap-4">
              <span className="font-medium text-zinc-300">Open clip to Editor</span>
              {renderHotkeyRecorder("quickEditHotkey", "Open clip to Editor")}
            </div>
            <div className="flex items-center justify-between gap-4">
              <span className="font-medium text-zinc-300">Manual Recording</span>
              {renderHotkeyRecorder("manualRecordHotkey", "Manual Recording")}
            </div>
            <div className="flex items-center justify-between gap-4">
              <span className="font-medium text-zinc-300">Back (Previous View)</span>
              {renderHotkeyRecorder("backHotkey", "Back (Previous View)")}
            </div>
          </SectionCard>

          {/* Capture & Quality */}
          <SectionCard title="Capture & Quality" className="space-y-3">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between gap-4">
                <label htmlFor="capture-source" className="font-medium text-zinc-300">
                  Record
                </label>
                <select
                  id="capture-source"
                  value={sourceValue}
                  onChange={(e) => {
                    const [source, id] = e.target.value.split(/:(.*)/s);
                    setDraft({
                      ...draft,
                      captureSource: source as CaptureSource,
                      // The main monitor is followed even if Windows renames it
                      captureMonitor: id && id !== monitors[0]?.id ? id : null,
                    });
                  }}
                  className={cx(ui.input.select, "w-52")}
                >
                  <option value="game">Game only</option>
                  {monitors.map((m) => (
                    <option key={m.id} value={`monitor:${m.id}`}>
                      Monitor {m.number}
                      {m.number === 1 && monitors.length > 1 ? ", main" : ""} ({m.width}×{m.height})
                    </option>
                  ))}
                  {isMonitorMissing && <option value={sourceValue}>Monitor not connected</option>}
                  {(monitors.length > 1 || draft.captureSource === "allTogether") && (
                    <option value="allTogether">All monitors, one clip</option>
                  )}
                  {(monitors.length > 1 || draft.captureSource === "allSeparate") && (
                    <option value="allSeparate">All monitors, separate clips</option>
                  )}
                </select>
              </div>
              <p className="text-[11px] leading-snug text-zinc-400">
                {sourceHelp[draft.captureSource]}
              </p>
            </div>

            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <label htmlFor="clip-length" className="font-medium text-zinc-300">
                  Clip Length
                </label>
                <span className="font-mono font-semibold text-zinc-200">
                  {formatClipLength(draft.replayBufferSecs)}
                </span>
              </div>
              <input
                id="clip-length"
                type="range"
                aria-valuetext={formatClipLength(draft.replayBufferSecs)}
                min={15}
                max={900}
                step={15}
                value={draft.replayBufferSecs}
                onChange={(e) => setDraft({ ...draft, replayBufferSecs: Number(e.target.value) })}
                className={cx("w-full", ui.input.range)}
              />
              <p
                className={cx(
                  "text-[11px] leading-snug",
                  isHeavy ? "text-amber-300" : "text-zinc-400"
                )}
              >
                Save Clip keeps the last {formatClipLength(draft.replayBufferSecs)}. Uses up to{" "}
                {formatRam(bufferMb)} of RAM.
                {isHeavy && " That is over half of this PC's memory and can slow down games."}
              </p>
            </div>

            <div className="flex items-center justify-between gap-4">
              <label htmlFor="video-quality" className="font-medium text-zinc-300">
                Quality
              </label>
              <select
                id="video-quality"
                value={draft.videoQuality}
                onChange={(e) =>
                  setDraft(
                    changeCaptureFormat(draft, { videoQuality: e.target.value as VideoQuality })
                  )
                }
                className={cx(ui.input.select, "w-52")}
              >
                {VIDEO_QUALITIES.map((q) => (
                  <option key={q.value} value={q.value}>
                    {q.label}
                  </option>
                ))}
              </select>
            </div>

            <div className="flex items-center justify-between gap-4">
              <label htmlFor="resolution" className="font-medium text-zinc-300">
                Resolution
              </label>
              <select
                id="resolution"
                value={`${draft.width}x${draft.height}`}
                onChange={(e) => {
                  const [w, h] = e.target.value.split("x").map(Number);
                  setDraft(changeCaptureFormat(draft, { width: w, height: h }));
                }}
                className={cx(ui.input.select, "w-52")}
              >
                <option value="1920x1080">1080p (1920×1080)</option>
                <option value="2560x1440">1440p (2560×1440)</option>
                <option value="1280x720">720p (1280×720)</option>
              </select>
            </div>

            <div className="flex items-center justify-between gap-4">
              <label htmlFor="frame-rate" className="font-medium text-zinc-300">
                Frame Rate
              </label>
              <select
                id="frame-rate"
                value={draft.fps}
                onChange={(e) =>
                  setDraft(changeCaptureFormat(draft, { fps: Number(e.target.value) }))
                }
                className={cx(ui.input.select, "w-52")}
              >
                <option value={120}>120 FPS</option>
                <option value={60}>60 FPS</option>
                <option value={30}>30 FPS</option>
              </select>
            </div>
            {draft.fps > 60 && (
              <p className="text-[11px] leading-snug text-zinc-400">
                Needs a display at 120 Hz or more and a game running at 120 FPS. Otherwise frames
                repeat.
              </p>
            )}

            <div className="flex items-center justify-between gap-4">
              <label htmlFor="bitrate" className="font-medium text-zinc-300">
                Max Bitrate (kbps)
              </label>
              <input
                id="bitrate"
                type="number"
                min={2000}
                max={100000}
                step={1000}
                value={draft.bitrateKbps}
                onChange={(e) => setDraft({ ...draft, bitrateKbps: Number(e.target.value) })}
                className={cx(ui.input.field, "w-52 px-3 py-1.5")}
              />
            </div>
          </SectionCard>

          {/* Audio */}
          <SectionCard title="Audio" className="space-y-3">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <span className="font-medium text-zinc-300">Microphone</span>
                <label className="flex cursor-pointer items-center gap-1.5 text-zinc-300">
                  <input
                    type="checkbox"
                    checked={draft.micEnabled}
                    onChange={(e) => setDraft({ ...draft, micEnabled: e.target.checked })}
                    className={ui.input.checkbox}
                  />
                  Record Mic
                </label>
              </div>
              <select
                aria-label="Microphone"
                disabled={!draft.micEnabled}
                value={draft.micDeviceId ?? ""}
                onChange={(e) => setDraft({ ...draft, micDeviceId: e.target.value || null })}
                className={cx(ui.input.select, "w-full")}
              >
                <option value="">System Default Microphone</option>
                {mics.map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.name}
                  </option>
                ))}
              </select>
            </div>
          </SectionCard>

          {/* Storage */}
          <SectionCard title="Storage" className="space-y-2.5">
            <div className="space-y-1.5">
              <label htmlFor="clip-folder" className="block font-medium text-zinc-300">Clips Folder</label>
              <div className="flex gap-2">
                <input
                  id="clip-folder"
                  type="text"
                  value={draft.clipFolder}
                  onChange={(e) => setDraft({ ...draft, clipFolder: e.target.value })}
                  className={cx(ui.input.field, "flex-1 px-3 py-1.5")}
                />
                <button
                  onClick={pickFolder}
                  className={cx(ui.button.secondary, "flex items-center gap-1.5 px-3 py-1.5")}
                >
                  <FolderOpen className="h-3.5 w-3.5" />
                  Browse
                </button>
              </div>
            </div>
          </SectionCard>

          {/* Startup & Behavior */}
          <SectionCard title="Startup & Behavior" className="space-y-2.5">
            <label className="flex cursor-pointer items-center gap-2.5 text-zinc-300">
              <input
                type="checkbox"
                checked={draft.autoOpenEditor}
                onChange={(e) => setDraft({ ...draft, autoOpenEditor: e.target.checked })}
                className={ui.input.checkbox}
              />
              Open the editor after saving a clip
            </label>
            <label className="flex cursor-pointer items-center gap-2.5 text-zinc-300">
              <input
                type="checkbox"
                checked={draft.bufferOnStartup}
                onChange={(e) => setDraft({ ...draft, bufferOnStartup: e.target.checked })}
                className={ui.input.checkbox}
              />
              Start the replay buffer automatically
            </label>
            <label className="flex cursor-pointer items-center gap-2.5 text-zinc-300">
              <input
                type="checkbox"
                checked={draft.launchOnStartup}
                onChange={(e) => setDraft({ ...draft, launchOnStartup: e.target.checked })}
                className={ui.input.checkbox}
              />
              Start with Windows (system tray)
            </label>
          </SectionCard>
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-zinc-800 px-5 py-3">
          <span className="mr-auto font-mono text-[11px] text-zinc-400">
            {typeof __APP_VERSION__ !== "undefined" ? __APP_VERSION__ : "v0.1.0"}
          </span>
          <button
            onClick={onClose}
            className={cx(ui.button.secondary, "px-3.5 py-1.5 text-xs font-medium")}
          >
            Cancel
          </button>
          <button
            onClick={handleSave}
            disabled={saving}
            className={cx(
              ui.button.primary,
              "flex items-center gap-1.5 px-4 py-1.5 text-xs font-semibold"
            )}
          >
            <Save className="h-3.5 w-3.5" />
            {saving ? "Saving..." : "Save Settings"}
          </button>
        </div>
      </div>
    </div>
  );
};
