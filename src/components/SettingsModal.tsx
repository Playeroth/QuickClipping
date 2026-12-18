import React, { useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { ChevronDown, FolderOpen, Save, X } from "lucide-react";
import { api, type AppSettings, type AudioDeviceInfo } from "../types/ipc";
import { useBackHotkey } from "../hooks/useBackHotkey";
import { cx, ui } from "../styles/ui";
import { SectionCard } from "./ui/primitives";

interface SettingsModalProps {
  settings: AppSettings;
  onSave: (next: AppSettings) => Promise<void>;
  onClose: () => void;
}

type HotkeyField = "clipHotkey" | "quickEditHotkey" | "manualRecordHotkey" | "backHotkey";

export const SettingsModal: React.FC<SettingsModalProps> = ({ settings, onSave, onClose }) => {
  const [draft, setDraft] = useState<AppSettings>(settings);
  const [mics, setMics] = useState<AudioDeviceInfo[]>([]);
  const [apps, setApps] = useState<string[]>([]);
  const [appMenuOpen, setAppMenuOpen] = useState(false);
  const appPickerRef = useRef<HTMLDivElement>(null);
  const [saving, setSaving] = useState(false);
  const [recordingField, setRecordingField] = useState<HotkeyField | null>(null);
  const [capturedPreview, setCapturedPreview] = useState<string>("");

  useEffect(() => {
    api.listAudioDevices().then(setMics).catch(() => {});
    api.listRunningApps().then(setApps).catch(() => {});
  }, []);

  useEffect(() => {
    if (!appMenuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (appPickerRef.current && !appPickerRef.current.contains(e.target as Node)) {
        setAppMenuOpen(false);
      }
    };
    window.addEventListener("mousedown", onPointerDown);
    return () => window.removeEventListener("mousedown", onPointerDown);
  }, [appMenuOpen]);

  const uniqueApps = useMemo(
    () => Array.from(new Map(apps.map((a) => [a.toLowerCase(), a])).values()),
    [apps]
  );

  const filteredApps = useMemo(() => {
    const query = (draft.isolatedAppExe ?? "").trim().toLowerCase();
    if (!query || uniqueApps.some((a) => a.toLowerCase() === query)) {
      return uniqueApps;
    }
    return uniqueApps.filter((a) => a.toLowerCase().includes(query));
  }, [uniqueApps, draft.isolatedAppExe]);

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

    api.startHotkeyCapture(field === "backHotkey").catch(() => {});

    return () => {
      active = false;
      window.removeEventListener("keydown", suppressKey, true);
      window.removeEventListener("keyup", suppressKey, true);
      window.removeEventListener("mousedown", onMouseDown, true);
      unlistenUpdate.then((fn) => fn());
      unlistenDone.then((fn) => fn());
      api.stopHotkeyCapture().catch(() => {});
    };
  }, [recordingField]);

  // Support Backwards hotkey (default Shift) to close Settings when not typing or recording a bind
  useBackHotkey({
    hotkey: draft.backHotkey,
    onTrigger: onClose,
    enabled: recordingField === null,
    allowEscape: true,
  });

  const renderHotkeyRecorder = (field: HotkeyField, placeholder: string) => {
    const val = draft[field];
    const isRecording = recordingField === field;
    const isEmpty = val.trim() === "";
    const displayValue = isRecording ? capturedPreview || "Press keys..." : val;

    return (
      <div data-hotkey-field={field} className="relative flex w-52 items-center">
        <button
          type="button"
          onClick={() => setRecordingField(isRecording ? null : field)}
          title="Click and press your key combination (Backspace to clear, Esc to cancel)"
          className={cx(
            "w-full cursor-pointer rounded-control border py-1.5 pl-2.5 pr-7 text-left font-mono text-xs outline-none transition",
            isRecording
              ? "border-zinc-200 bg-accent text-white"
              : isEmpty
                ? "border-zinc-700 bg-zinc-900 text-red-400 hover:border-zinc-500"
                : "border-zinc-700 bg-zinc-900 text-zinc-100 hover:border-zinc-500"
          )}
        >
          {displayValue || placeholder}
        </button>
        {!isEmpty && !isRecording && (
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setDraft((d) => ({ ...d, [field]: "" }));
            }}
            title="Clear bind"
            className="absolute right-1.5 rounded-chip p-0.5 text-zinc-500 hover:bg-zinc-800 hover:text-zinc-200"
          >
            <X className="h-3 w-3" />
          </button>
        )}
      </div>
    );
  };

  const pickFolder = async () => {
    const selected = await open({ directory: true, multiple: false, defaultPath: draft.clipFolder });
    if (typeof selected === "string" && selected.length > 0) {
      setDraft((d) => ({ ...d, clipFolder: selected }));
    }
  };

  const handleSave = async () => {
    setSaving(true);
    try {
      await onSave(draft);
      onClose();
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className={ui.modal.backdrop}>
      <div className={ui.modal.shell}>
        <div className="flex items-center justify-between border-b border-zinc-800 px-5 py-3">
          <h2 className="text-sm font-semibold text-zinc-100">QuickClipping Settings</h2>
          <button onClick={onClose} className={ui.button.iconGhost}>
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="flex-1 space-y-3.5 overflow-y-auto px-5 py-4 text-xs">
          {/* 1. Storage */}
          <SectionCard title="Storage" className="space-y-2.5">
            <div className="space-y-1.5">
              <label className="block font-medium text-zinc-300">Clips Folder</label>
              <div className="flex gap-2">
                <input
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

          {/* 2. Capture & Quality */}
          <SectionCard title="Capture & Quality" className="space-y-3">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <label className="font-medium text-zinc-300">RAM Replay Buffer</label>
                <span className="font-mono font-semibold text-zinc-200">
                  {draft.replayBufferSecs}s
                </span>
              </div>
              <input
                type="range"
                min={30}
                max={300}
                step={15}
                value={draft.replayBufferSecs}
                onChange={(e) => setDraft({ ...draft, replayBufferSecs: Number(e.target.value) })}
                className={cx("w-full", ui.input.range)}
              />
            </div>

            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Resolution</label>
              <select
                value={`${draft.width}x${draft.height}`}
                onChange={(e) => {
                  const [w, h] = e.target.value.split("x").map(Number);
                  setDraft({ ...draft, width: w, height: h });
                }}
                className={cx(ui.input.field, "w-52 px-2.5 py-1.5")}
              >
                <option value="1920x1080">1080p (1920×1080)</option>
                <option value="2560x1440">1440p (2560×1440)</option>
                <option value="1280x720">720p (1280×720)</option>
              </select>
            </div>

            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Frame Rate</label>
              <select
                value={draft.fps}
                onChange={(e) => setDraft({ ...draft, fps: Number(e.target.value) })}
                className={cx(ui.input.field, "w-52 px-2.5 py-1.5")}
              >
                <option value={60}>60 FPS</option>
                <option value={30}>30 FPS</option>
              </select>
            </div>

            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Video Bitrate (kbps)</label>
              <input
                type="number"
                min={2000}
                max={50000}
                step={1000}
                value={draft.bitrateKbps}
                onChange={(e) => setDraft({ ...draft, bitrateKbps: Number(e.target.value) })}
                className={cx(ui.input.field, "w-52 px-3 py-1.5")}
              />
            </div>
          </SectionCard>

          {/* 3. Audio */}
          <SectionCard title="Audio" className="space-y-3">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <label className="font-medium text-zinc-300">Microphone</label>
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
                disabled={!draft.micEnabled}
                value={draft.micDeviceId ?? ""}
                onChange={(e) => setDraft({ ...draft, micDeviceId: e.target.value || null })}
                className={cx(ui.input.field, "w-full px-2.5 py-1.5")}
              >
                <option value="">System Default Microphone</option>
                {mics.map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.name}
                  </option>
                ))}
              </select>
            </div>

            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Priority Isolated App</label>
              <div ref={appPickerRef} className="relative w-52">
                <input
                  value={draft.isolatedAppExe ?? ""}
                  onFocus={() => setAppMenuOpen(true)}
                  onChange={(e) => {
                    setDraft({ ...draft, isolatedAppExe: e.target.value.trim() || null });
                    setAppMenuOpen(true);
                  }}
                  onKeyDown={(e) => {
                    if (e.key === "Escape" && appMenuOpen) {
                      e.preventDefault();
                      e.stopPropagation();
                      setAppMenuOpen(false);
                    }
                  }}
                  placeholder="app.exe"
                  className={cx(ui.input.field, "w-full py-1.5 pl-2.5 pr-7")}
                />
                <button
                  type="button"
                  tabIndex={-1}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => setAppMenuOpen((o) => !o)}
                  className="absolute inset-y-0 right-0 flex w-7 items-center justify-center text-zinc-400 transition hover:text-zinc-100"
                  title="Show running apps"
                >
                  <ChevronDown
                    className={cx("h-3.5 w-3.5 transition-transform", appMenuOpen && "rotate-180")}
                  />
                </button>
                {appMenuOpen && filteredApps.length > 0 && (
                  <div className={ui.dropdown.menu}>
                    {filteredApps.map((a) => {
                      const selected =
                        (draft.isolatedAppExe ?? "").toLowerCase() === a.toLowerCase();
                      return (
                        <button
                          key={a}
                          type="button"
                          onMouseDown={(e) => e.preventDefault()}
                          onClick={() => {
                            setDraft({ ...draft, isolatedAppExe: a });
                            setAppMenuOpen(false);
                          }}
                          className={cx(
                            ui.dropdown.item,
                            selected && ui.dropdown.itemSelected
                          )}
                        >
                          <span className="truncate">{a}</span>
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>
            </div>
          </SectionCard>

          {/* 4. Hotkeys (None binds highlighted in red) */}
          <SectionCard title="Hotkeys" className="space-y-3">
            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Save Clip</label>
              {renderHotkeyRecorder("clipHotkey", "none")}
            </div>

            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Open Recent Clip to Editor</label>
              {renderHotkeyRecorder("quickEditHotkey", "none")}
            </div>

            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Manual Recording</label>
              {renderHotkeyRecorder("manualRecordHotkey", "none")}
            </div>

            <div className="flex items-center justify-between gap-4">
              <label className="font-medium text-zinc-300">Backwards (Previous View)</label>
              {renderHotkeyRecorder("backHotkey", "none")}
            </div>
          </SectionCard>

          {/* 5. Startup & Behavior */}
          <SectionCard title="Startup & Behavior" className="space-y-2.5">
            <label className="flex cursor-pointer items-center gap-2.5 text-zinc-300">
              <input
                type="checkbox"
                checked={draft.autoOpenEditor}
                onChange={(e) => setDraft({ ...draft, autoOpenEditor: e.target.checked })}
                className={ui.input.checkbox}
              />
              Auto-open Editor on Clipping
            </label>
            <label className="flex cursor-pointer items-center gap-2.5 text-zinc-300">
              <input
                type="checkbox"
                checked={draft.bufferOnStartup}
                onChange={(e) => setDraft({ ...draft, bufferOnStartup: e.target.checked })}
                className={ui.input.checkbox}
              />
              Always auto start Replay-Buffer
            </label>
            <label className="flex cursor-pointer items-center gap-2.5 text-zinc-300">
              <input
                type="checkbox"
                checked={draft.launchOnStartup}
                onChange={(e) => setDraft({ ...draft, launchOnStartup: e.target.checked })}
                className={ui.input.checkbox}
              />
              Auto start with Windows (minimized to system Tray)
            </label>
          </SectionCard>
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-zinc-800 px-5 py-3">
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
