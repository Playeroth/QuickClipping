import React from "react";
import {
  Crop,
  Eraser,
  Pause,
  Play,
  Scissors,
  Trash2,
  Undo2,
  Volume2,
  VolumeX,
  X,
  ZoomIn,
} from "lucide-react";
import { mediaUrl } from "../../types/ipc";
import type { RippleLayout } from "../../state/editorReducer";
import type { OverlayMode } from "./RegionOverlayLayer";
import { formatTime } from "../../utils/format";
import { cx, ui } from "../../styles/ui";

interface RulerTick {
  posPct: number;
  label?: string;
  major: boolean;
}

interface TrimPreview {
  clipIndex: number;
  kind: "trim-start" | "trim-end";
  value: number;
}

interface EditorTimelineDockProps {
  timelineRef: React.RefObject<HTMLDivElement | null>;
  previewVolume: number;
  previewMuted: boolean;
  onTogglePreviewMute: () => void;
  onChangePreviewVolume: (value: number) => void;
  playing: boolean;
  onTogglePlay: () => void;
  currentTime: number;
  totalDur: number;
  overlayMode: OverlayMode;
  zoomOverlayCount: number;
  cutoutCount: number;
  hasBlanks: boolean;
  canUndo: boolean;
  onToggleZoomMode: () => void;
  onClearZoomOverlays: () => void;
  onToggleCutoutMode: () => void;
  onClearCutouts: () => void;
  onKeepAround: (seconds: number) => void;
  waveformPath: string | null;
  /** The single kept piece can be dragged along the clip. */
  canSlide: boolean;
  onStartSlide: (e: React.MouseEvent) => void;
  onStartScrub: (e: React.MouseEvent) => void;
  onSplitAtPlayhead: () => void;
  onDeleteAllBlanks: () => void;
  onUndo: () => void;
  onDeselectOutside: () => void;
  onStartRulerScrub: (e: React.MouseEvent<HTMLDivElement>) => void;
  rulerTicks: RulerTick[];
  visualPlayhead: number;
  totalVisualDur: number;
  ripple: RippleLayout;
  selectedIndex: number | null;
  clipCount: number;
  filmstripPath: string | null;
  timelineWidthPx: number;
  trimPreview: TrimPreview | null;
  onSelectSegment: (index: number, isBlank: boolean) => void;
  onDeleteSegment: (index: number, isBlank: boolean) => void;
  onStartTrim: (
    kind: "trim-start" | "trim-end",
    clipIndex: number,
    initialValue: number,
    e: React.MouseEvent
  ) => void;
}

/** Memoized: the dock re-renders on every playback frame, but these only change with the layout. */
const RulerTicks = React.memo(({ ticks }: { ticks: RulerTick[] }) => (
  <>
    {ticks.map((tk, idx) => (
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
          className={`mt-1.5 w-px ${tk.major ? "h-2.5 bg-zinc-400" : "h-1.5 bg-zinc-600"}`}
        />
      </div>
    ))}
  </>
));
RulerTicks.displayName = "RulerTicks";

/** Lengths offered by the one-key cut, in the order of the keys 1, 2 and 3. */
export const KEEP_LENGTHS = [10, 15, 30] as const;

interface WaveformProps {
  path: string;
  start: number;
  duration: number;
  totalDuration: number;
}

const Waveform = React.memo(({ path, start, duration, totalDuration }: WaveformProps) => {
  const hidden = totalDuration - duration;
  return (
    <div
      className="pointer-events-none absolute inset-0 bg-gradient-to-t from-black/55 to-black/5"
    >
      <div
        className="h-full w-full bg-no-repeat opacity-90"
        style={{
          backgroundImage: `url("${mediaUrl(path)}")`,
          backgroundSize: `${(totalDuration / duration) * 100}% 100%`,
          backgroundPosition: `${hidden > 0.001 ? (start / hidden) * 100 : 0}% 0%`,
        }}
      />
    </div>
  );
});
Waveform.displayName = "Waveform";

interface FilmstripTilesProps {
  path: string;
  start: number;
  duration: number;
  totalDuration: number;
  tileCount: number;
}

const FilmstripTiles = React.memo(
  ({ path, start, duration, totalDuration, tileCount }: FilmstripTilesProps) => {
    const backgroundImage = `url("${mediaUrl(path)}")`;
    return (
      <>
        {Array.from({ length: tileCount }, (_, i) => {
          const sampleT = start + ((i + 0.5) / tileCount) * duration;
          const frameIdx = Math.max(0, Math.min(19, Math.floor((sampleT / totalDuration) * 20)));
          return (
            <div
              key={i}
              className="h-full shrink-0 bg-no-repeat"
              style={{
                width: `${100 / tileCount}%`,
                backgroundImage,
                backgroundSize: "2000% 100%",
                backgroundPosition: `${(frameIdx / 19) * 100}% 0%`,
              }}
            />
          );
        })}
      </>
    );
  }
);
FilmstripTiles.displayName = "FilmstripTiles";

export const EditorTimelineDock: React.FC<EditorTimelineDockProps> = ({
  timelineRef,
  previewVolume,
  previewMuted,
  onTogglePreviewMute,
  onChangePreviewVolume,
  playing,
  onTogglePlay,
  currentTime,
  totalDur,
  overlayMode,
  zoomOverlayCount,
  cutoutCount,
  hasBlanks,
  canUndo,
  onToggleZoomMode,
  onClearZoomOverlays,
  onToggleCutoutMode,
  onClearCutouts,
  onKeepAround,
  waveformPath,
  canSlide,
  onStartSlide,
  onStartScrub,
  onSplitAtPlayhead,
  onDeleteAllBlanks,
  onUndo,
  onDeselectOutside,
  onStartRulerScrub,
  rulerTicks,
  visualPlayhead,
  totalVisualDur,
  ripple,
  selectedIndex,
  clipCount,
  filmstripPath,
  timelineWidthPx,
  trimPreview,
  onSelectSegment,
  onDeleteSegment,
  onStartTrim,
}) => {
  return (
    <div className="flex shrink-0 flex-col border-t border-zinc-800 bg-zinc-900/95">
      {/* Playback & Cut Toolbar (framed with bottom border to mark the top boundary of the playback ruler) */}
      <div className={cx("grid grid-cols-[1fr_auto_1fr] items-center gap-3", ui.card.toolbar)}>
        <div className="flex items-center gap-2" title="Editor Preview Volume">
          <button
            onClick={onTogglePreviewMute}
            className={cx(
              "flex h-7 w-7 shrink-0 items-center justify-center rounded-control transition",
              previewMuted || previewVolume === 0
                ? "bg-red-950/70 text-red-400 hover:bg-red-900/60"
                : "bg-zinc-800 text-zinc-300 hover:bg-zinc-700"
            )}
            title={previewMuted ? "Unmute" : "Mute"}
            aria-label={previewMuted ? "Unmute preview" : "Mute preview"}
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
            onChange={(e) => onChangePreviewVolume(Number(e.target.value))}
            className={cx("w-20", ui.input.range)}
            aria-label="Editor preview volume"
          />
          <span className="w-10 font-mono text-[11px] text-zinc-400">
            {previewMuted ? "0%" : `${Math.round(previewVolume * 100)}%`}
          </span>
        </div>

        <div className="flex items-center justify-center gap-2.5">
          <button
            onClick={onTogglePlay}
            className={cx(ui.button.primary, "flex h-8 w-8 items-center justify-center")}
            title={playing ? "Pause (Space)" : "Play (Space)"}
            aria-label={playing ? "Pause" : "Play"}
          >
            {playing ? <Pause className="h-4 w-4" /> : <Play className="h-4 w-4" />}
          </button>
          <span className="whitespace-nowrap font-mono text-xs text-zinc-200">
            {formatTime(currentTime)} <span className="text-zinc-400">/ {formatTime(totalDur)}</span>
          </span>
        </div>

        <div className="flex items-center justify-end gap-1.5">
          <div
            role="group"
            aria-label="Keep only this much around the playhead"
            className="mr-1.5 flex shrink-0 items-center gap-px overflow-hidden rounded-control bg-accent text-xs font-medium"
          >
            <span className="whitespace-nowrap pl-2.5 pr-1 text-zinc-100">Keep only</span>
            {KEEP_LENGTHS.map((secs, i) => (
              <button
                key={secs}
                onClick={() => onKeepAround(secs)}
                disabled={totalDur <= secs}
                className="px-2 py-1.5 text-zinc-100 transition hover:bg-accent-hover disabled:opacity-40"
                title={`Cut everything except ${secs} seconds around the playhead (${i + 1})`}
                aria-label={`Keep ${secs} seconds around the playhead`}
              >
                {secs}s
              </button>
            ))}
          </div>
          <button
            onClick={onToggleZoomMode}
            className={cx(
              overlayMode === "zoom" ? ui.button.primary : ui.button.secondary,
              "flex shrink-0 items-center gap-1.5 whitespace-nowrap px-2.5 py-1.5 text-xs font-medium"
            )}
            title="Magnify part of the picture (Z)"
            aria-pressed={overlayMode === "zoom"}
          >
            <ZoomIn className="h-3.5 w-3.5" />
            Zoom{zoomOverlayCount > 0 ? ` (${zoomOverlayCount})` : ""}
          </button>
          {zoomOverlayCount > 0 && (
            <button
              onClick={onClearZoomOverlays}
              className={cx(
                ui.button.secondary,
                "px-2 py-1.5 text-xs text-zinc-400 hover:text-zinc-100"
              )}
              title="Clear zoom areas"
              aria-label="Clear zoom areas"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          )}
          <button
            onClick={onToggleCutoutMode}
            className={cx(
              overlayMode === "cutout" ? ui.button.primary : ui.button.secondary,
              "flex shrink-0 items-center gap-1.5 whitespace-nowrap px-2.5 py-1.5 text-xs font-medium"
            )}
            title="Black out part of the picture (X)"
            aria-pressed={overlayMode === "cutout"}
          >
            <Crop className="h-3.5 w-3.5" />
            Hide{cutoutCount > 0 ? ` (${cutoutCount})` : ""}
          </button>
          {cutoutCount > 0 && (
            <button
              onClick={onClearCutouts}
              className={cx(
                ui.button.secondary,
                "px-2 py-1.5 text-xs text-zinc-400 hover:text-zinc-100"
              )}
              title="Clear hidden areas"
              aria-label="Clear hidden areas"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          )}
          <button
            onClick={onSplitAtPlayhead}
            className={cx(
              ui.button.secondary,
              "flex shrink-0 items-center gap-1.5 whitespace-nowrap px-2.5 py-1.5 text-xs font-medium"
            )}
            title="Split at playhead (W)"
          >
            <Scissors className="h-3.5 w-3.5 text-zinc-300" />
            Split
          </button>
          {/* Always there, so the buttons never move under the mouse after a cut */}
            <button
              onClick={onDeleteAllBlanks}
              disabled={!hasBlanks}
              className={cx(ui.button.secondary, "shrink-0 p-2")}
              title="Hide the removed parts from the timeline (S). They are never exported."
              aria-label="Hide removed parts"
            >
              <Eraser className="h-3.5 w-3.5 text-zinc-300" />
            </button>
          <button
            onClick={onUndo}
            disabled={!canUndo}
            className={cx(ui.button.secondary, "shrink-0 p-2")}
            title="Undo (Ctrl+Z)"
            aria-label="Undo"
          >
            <Undo2 className="h-3.5 w-3.5" />
          </button>
        </div>
      </div>

      {/* Interactive Per-Clip Filmstrip Timeline */}
      <div className="space-y-1 px-4 pt-2 pb-3" onMouseDown={onDeselectOutside}>
        <div className="px-4 pt-1 pb-1.5">
          {/* Enlarged Clickable & Draggable Playback Ruler Zone separated by a clean divider line */}
          <div
            onMouseDown={onStartRulerScrub}
            title="Scrub"
            className="relative mb-2.5 h-10 w-full cursor-ew-resize select-none border-b border-zinc-700/80 pb-1"
          >
            <RulerTicks ticks={rulerTicks} />
            {/* Draggable Playhead cap on ruler */}
            <div
              style={{ left: `${(visualPlayhead / totalVisualDur) * 100}%` }}
              className="absolute bottom-0.5 z-30 h-3.5 w-3.5 -translate-x-1/2 cursor-grab rounded-t-[2px] rounded-b-full bg-white shadow active:cursor-grabbing"
            />
          </div>

          <div ref={timelineRef} className="relative h-16 w-full select-none">
            {/* Independent Clip & Blank Instances — clicking selects THAT clip or blank */}
            {ripple.keptSegments.map((seg, i) => {
              const widthPct = ((seg.visualEnd - seg.visualStart) / totalVisualDur) * 100;
              const segDur = Math.max(0.01, seg.range.end - seg.range.start);
              const isSelected = selectedIndex === i;
              const isBlank = seg.kind === "blank";
              const canDelete = isBlank || clipCount > 1;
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
              const rawLeftPct =
                ((seg.visualStart - (seg.range.start - effRangeStart)) / totalVisualDur) * 100;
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
                    onSelectSegment(i, isBlank);
                    if (e.button !== 0) return;
                    // A click always jumps to that moment; dragging moves the kept piece
                    if (canSlide && !isBlank) onStartSlide(e);
                    else onStartScrub(e);
                  }}
                  title={canSlide && !isBlank ? "Drag to move this piece along the clip" : undefined}
                  onDoubleClick={(e) => {
                    e.stopPropagation();
                    if (isSelected && canDelete) onDeleteSegment(i, isBlank);
                  }}
                  style={{
                    left: `calc(${effLeftPct}% + ${i > 0 ? 1 : 0}px)`,
                    width: `calc(${effWidthPct}% - ${ripple.keptSegments.length > 1 ? 2 : 0}px)`,
                  }}
                  className={`group absolute inset-y-0 ${
                    canSlide && !isBlank ? "cursor-grab active:cursor-grabbing" : "cursor-pointer"
                  } ${isSelected ? "z-20" : "z-10"}`}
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
                    {isBlank && waveformPath && (
                      <div className="absolute inset-0 opacity-35">
                        <Waveform
                          path={waveformPath}
                          start={seg.range.start}
                          duration={segDur}
                          totalDuration={totalDur}
                        />
                      </div>
                    )}
                    {isBlank ? (
                      <div className="relative flex h-full w-full items-center justify-center bg-[repeating-linear-gradient(-45deg,rgba(63,63,70,0.22),rgba(63,63,70,0.22)_6px,transparent_6px,transparent_12px)]">
                        {widthPct > 8 && !isSelected && (
                          <span className="text-[11px] font-medium uppercase tracking-wider text-zinc-400">
                            Removed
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
                        <FilmstripTiles
                          path={filmstripPath}
                          start={effRangeStart}
                          duration={effSegDur}
                          totalDuration={totalDur}
                          tileCount={tileCount}
                        />
                      </div>
                    ) : (
                      <div className="h-full w-full bg-zinc-800/60" />
                    )}
                    {!isBlank && waveformPath && (
                      <Waveform
                        path={waveformPath}
                        start={effRangeStart}
                        duration={effSegDur}
                        totalDuration={totalDur}
                      />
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
                          onDeleteSegment(i, isBlank);
                        }}
                        title={isBlank ? "Close this gap (D)" : "Delete (D)"}
                        aria-label={isBlank ? "Close this gap" : "Delete segment"}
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
                        onMouseDown={(e) => onStartTrim("trim-start", i, seg.range.start, e)}
                        style={{ left: `${leftInsetPct}%` }}
                        className="absolute -inset-y-[3px] z-30 flex w-3.5 -translate-x-full cursor-ew-resize items-center justify-center rounded-l-[3px] bg-zinc-200 shadow-lg hover:bg-white"
                        title="Drag to trim start (Q trims to playhead)"
                      >
                        <div className="h-5 w-1 rounded-[1px] bg-zinc-900/75" />
                      </div>
                      <div
                        onMouseDown={(e) => onStartTrim("trim-end", i, seg.range.end, e)}
                        style={{ right: `${rightInsetPct}%` }}
                        className="absolute -inset-y-[3px] z-30 flex w-3.5 translate-x-full cursor-ew-resize items-center justify-center rounded-r-[3px] bg-zinc-200 shadow-lg hover:bg-white"
                        title="Drag to trim end (E trims to playhead)"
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
                          className={`pointer-events-none absolute -top-7 z-50 whitespace-nowrap rounded-[2px] bg-zinc-100 px-1.5 py-0.5 font-mono text-[11px] font-semibold text-zinc-950 shadow ${
                            trimPreview.kind === "trim-start"
                              ? "-translate-x-1/2"
                              : "translate-x-1/2"
                          }`}
                        >
                          {formatTime(previewDur)} ({previewDelta >= 0 ? "+" : ""}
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
  );
};
