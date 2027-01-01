import React from "react";
import {
  Check,
  Copy,
  FolderOpen,
  PanelRightClose,
  PanelRightOpen,
  Volume2,
  VolumeX,
  X,
} from "lucide-react";
import type { AudioTrackMix, CompressionPlan, ExportResult } from "../../types/ipc";
import { formatDecimalMb, formatReadableDuration } from "../../utils/format";
import { cx, ui } from "../../styles/ui";
import { SectionCard } from "../ui/primitives";

interface EditorConfigSidebarProps {
  toolsWidth: number;
  configCollapsed: boolean;
  resizingTools: boolean;
  onCollapse: () => void;
  onExpand: () => void;
  onStartResizeTools: () => void;
  onResetToolsWidth: () => void;
  plan: CompressionPlan | null;
  cutoutCount: number;
  zoomOverlayCount: number;
  audioTracks: AudioTrackMix[];
  soloIndices: number[];
  onUnmuteAllAudio: () => void;
  onToggleAudioMute: (idx: number) => void;
  onToggleAudioOnly: (idx: number) => void;
  onChangeAudioVolume: (idx: number, volume: number) => void;
  sizeMbValue: number;
  sizeMbInput: string;
  onSelectSizeMbPreset: (value: number) => void;
  onChangeSizeMbInput: (raw: string) => void;
  onCommitSizeMbExpression: (raw: string) => void;
  onWheelSizeMb: (deltaY: number) => void;
  allowAutoDownscale: boolean;
  onChangeAllowAutoDownscale: (checked: boolean) => void;
  useCpuTwoPass: boolean;
  onChangeUseCpuTwoPass: (checked: boolean) => void;
  exporting: boolean;
  exportProgress: number;
  exportError: string | null;
  lastExport: ExportResult | null;
  copiedFlash: boolean;
  exportIsUpToDate: boolean;
  isPending: boolean;
  pendingError: string | null;
  onPrimaryExportOrCopy: () => void;
  onCancelExport: () => void;
  onRevealClip: () => void;
}

export const EditorConfigSidebar: React.FC<EditorConfigSidebarProps> = React.memo(
  ({
    toolsWidth,
    configCollapsed,
    resizingTools,
    onCollapse,
    onExpand,
    onStartResizeTools,
    onResetToolsWidth,
    plan,
    cutoutCount,
    zoomOverlayCount,
    audioTracks,
    soloIndices,
    onUnmuteAllAudio,
    onToggleAudioMute,
    onToggleAudioOnly,
    onChangeAudioVolume,
    sizeMbValue,
    sizeMbInput,
    onSelectSizeMbPreset,
    onChangeSizeMbInput,
    onCommitSizeMbExpression,
    onWheelSizeMb,
    allowAutoDownscale,
    onChangeAllowAutoDownscale,
    useCpuTwoPass,
    onChangeUseCpuTwoPass,
    exporting,
    exportProgress,
    exportError,
    lastExport,
    copiedFlash,
    exportIsUpToDate,
    isPending,
    pendingError,
    onPrimaryExportOrCopy,
    onCancelExport,
    onRevealClip,
  }) => {
    const targetMb: number | null = sizeMbValue <= 0 ? null : sizeMbValue;

    if (configCollapsed) {
      return (
        <div className="flex shrink-0 flex-col items-center justify-between border-l border-zinc-800 bg-zinc-900/90 px-1.5 py-2.5">
          <button
            onClick={onExpand}
            className="flex flex-col items-center gap-2 rounded-control p-1.5 text-zinc-300 hover:bg-zinc-800 hover:text-white"
            title="Expand Config panel"
          >
            <PanelRightOpen className="h-4 w-4" />
            <span className="text-[11px] font-semibold uppercase tracking-wider [writing-mode:vertical-rl]">
              Config
            </span>
          </button>
          {/* Expands too, so progress, errors and Cancel are visible */}
          <button
            onClick={() => {
              onExpand();
              if (!exporting) onPrimaryExportOrCopy();
            }}
            disabled={isPending}
            title={exportIsUpToDate ? "Copy Export" : "Export & Copy (replaces the original)"}
            aria-label={exportIsUpToDate ? "Copy Export" : "Export & Copy"}
            className={cx(
              exportIsUpToDate ? ui.button.success : ui.button.primary,
              "flex h-8 w-8 items-center justify-center"
            )}
          >
            <Copy className="h-4 w-4" />
          </button>
        </div>
      );
    }

    return (
      <>
        {/* Draggable Sidebar Resize Handle */}
        <div
          onMouseDown={(e) => {
            e.preventDefault();
            onStartResizeTools();
          }}
          onDoubleClick={onResetToolsWidth}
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
            <div className="flex min-w-0 items-center gap-2">
              <button
                onClick={onCollapse}
                className="rounded-chip p-1.5 text-zinc-400 hover:bg-zinc-800 hover:text-zinc-100"
                title="Collapse Config panel"
                aria-label="Collapse Config panel"
              >
                <PanelRightClose className="h-3.5 w-3.5" />
              </button>
              <span className="text-xs font-semibold uppercase tracking-wider text-zinc-200">
                Config
              </span>
            </div>
            {plan && (
              <span className="truncate text-[11px] font-medium text-zinc-400">
                {plan.streamCopy && cutoutCount === 0 && zoomOverlayCount === 0
                  ? "Lossless Copy"
                  : plan.videoCopy && cutoutCount === 0 && zoomOverlayCount === 0
                    ? "Lossless Video"
                    : `${plan.outputHeight}p${Math.round(plan.outputFps)}${
                      plan.videoKbps ? ` • ${(plan.videoKbps / 1000).toFixed(1)} Mbps` : ""
                    }`}
              </span>
            )}
          </div>

          <div className="flex-1 space-y-3 overflow-y-auto p-3.5" inert={exporting}>
            {/* Audios */}
            <SectionCard variant="sidebar" className="space-y-2.5">
              <div className="flex items-center justify-between gap-2">
                <span className="text-xs font-semibold text-zinc-200">Audios</span>
                <div className="flex items-center gap-1.5">
                  {(soloIndices.length > 0 || audioTracks.some((t) => t.muted)) && (
                    <button
                      onClick={onUnmuteAllAudio}
                      className="h-6 rounded-chip bg-zinc-800 px-2 text-[11px] font-medium text-zinc-300 hover:bg-zinc-700 hover:text-white"
                      title="Unmute All"
                    >
                      All On
                    </button>
                  )}
                </div>
              </div>
              <div className="space-y-3">
                {audioTracks.length === 0 ? (
                  <p className="text-[11px] text-zinc-400">No audio captured in this clip.</p>
                ) : (
                  audioTracks.map((track, idx) => {
                    const isSoloed = soloIndices.includes(idx);
                    return (
                      <div key={track.trackIndex} className="space-y-1">
                        <div className="flex items-center justify-between gap-2">
                          <div className="flex min-w-0 items-center gap-1.5">
                            <button
                              onClick={() => onToggleAudioMute(idx)}
                              className={cx(
                                "rounded-chip p-1 transition",
                                track.muted
                                  ? "bg-red-950/80 text-red-400 hover:bg-red-900/70"
                                  : "bg-zinc-800 text-zinc-200 hover:bg-zinc-700"
                              )}
                              title={track.muted ? "Unmute track" : "Mute track"}
                              aria-label={`Mute ${track.label}`}
                              aria-pressed={track.muted}
                            >
                              {track.muted ? (
                                <VolumeX className="h-3.5 w-3.5" />
                              ) : (
                                <Volume2 className="h-3.5 w-3.5" />
                              )}
                            </button>
                            {audioTracks.length > 1 && (
                              <button
                                onClick={() => onToggleAudioOnly(idx)}
                                className={cx(
                                  "h-6 shrink-0 rounded-chip px-2 text-[11px] font-semibold transition",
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
                          aria-label={`${track.label} volume`}
                          min={0}
                          max={2}
                          step={0.05}
                          disabled={track.muted}
                          value={track.volume}
                          onChange={(e) => onChangeAudioVolume(idx, parseFloat(e.target.value))}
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
                  onClick={() => onSelectSizeMbPreset(0)}
                  className={cx(
                    "py-1.5 text-[11px] font-medium",
                    sizeMbValue === 0 ? ui.button.primary : ui.button.subtle
                  )}
                >
                  Original
                </button>
                <button
                  onClick={() => onSelectSizeMbPreset(20)}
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
                  aria-label="Target size in MB"
                  value={sizeMbInput}
                  onChange={(e) => onChangeSizeMbInput(e.target.value)}
                  onBlur={() => onCommitSizeMbExpression(sizeMbInput)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") {
                      onCommitSizeMbExpression(sizeMbInput);
                      e.currentTarget.blur();
                    }
                  }}
                  onWheel={(e) => {
                    e.preventDefault();
                    onWheelSizeMb(e.deltaY);
                  }}
                  placeholder="0"
                  title="Target MB (0 = Original, mousewheel or math)"
                  className="w-full bg-transparent text-center font-mono text-xs text-zinc-100 placeholder-zinc-400 outline-none"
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
                    "flex items-center gap-2",
                    targetMb === null ? "text-zinc-500" : "cursor-pointer"
                  )}
                  title="Automatically lowers FPS or resolution when compressing long clips into small MB targets"
                >
                  <input
                    type="checkbox"
                    checked={allowAutoDownscale}
                    disabled={targetMb === null}
                    onChange={(e) => onChangeAllowAutoDownscale(e.target.checked)}
                    className={ui.input.checkbox}
                  />
                  Lower resolution if needed to fit size
                </label>
                <label
                  className="flex cursor-pointer items-center gap-2"
                  title="Encodes on CPU (x264) using real 2-pass encoding in Target MB mode (single-pass CRF in Original mode) — slower, tighter size accuracy at low bitrates"
                >
                  <input
                    type="checkbox"
                    checked={useCpuTwoPass}
                    onChange={(e) => onChangeUseCpuTwoPass(e.target.checked)}
                    className={ui.input.checkbox}
                  />
                  CPU x264 (2-pass in Target MB)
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
                  onClick={onCancelExport}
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
                {!isPending && !exportIsUpToDate && (
                  <p className="text-[11px] leading-snug text-zinc-400">
                    {audioTracks.length > 1
                      ? "Replaces the original and merges its audio tracks. Can't be undone."
                      : "Replaces the original clip. Can't be undone."}
                  </p>
                )}
                <button
                  onClick={onPrimaryExportOrCopy}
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
                  onClick={onRevealClip}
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
    );
  }
);

EditorConfigSidebar.displayName = "EditorConfigSidebar";
