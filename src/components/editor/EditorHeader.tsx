import React from "react";
import { ArrowLeft, ChevronLeft, ChevronRight, Trash2 } from "lucide-react";
import { cx, ui } from "../../styles/ui";
import { Kbd } from "../ui/primitives";

interface EditorHeaderProps {
  fileName: string;
  width: number;
  height: number;
  fps: number;
  backHotkey: string;
  onBack: () => void;
  backDisabled: boolean;
  /** Index in the clip list (newest first), or -1 while the clip is still being saved. */
  position: number;
  clipCount: number;
  onGoToClip: (index: number) => void;
  onDeleteClip: () => void;
}

export const EditorHeader: React.FC<EditorHeaderProps> = React.memo(
  ({ fileName, width, height, fps, backHotkey, onBack, backDisabled, position, clipCount, onGoToClip, onDeleteClip }) => {
    return (
      <header className="flex shrink-0 items-center justify-between border-b border-zinc-800 bg-zinc-900/90 px-4 py-2">
        <div className="flex min-w-0 items-center gap-3">
          <button
            onClick={onBack}
            disabled={backDisabled}
            className={cx(
              ui.button.secondary,
              "flex items-center gap-1.5 px-2.5 py-1.5 text-xs font-medium"
            )}
            title={backHotkey ? `Clips (${backHotkey})` : "Clips"}
          >
            <ArrowLeft className="h-3.5 w-3.5" />
            Clips
          </button>
          <div className="min-w-0">
            <h2 className="truncate text-sm font-semibold text-zinc-100">{fileName}</h2>
            <p className="text-[11px] text-zinc-400">
              {width}×{height} @ {Math.round(fps)}fps
            </p>
          </div>
        </div>

        <div className="flex shrink-0 items-center gap-3 text-[11px] text-zinc-400">
          <div className="hidden items-center gap-2 min-[1100px]:flex">
            <span>
              <Kbd>Space</Kbd> Play
            </span>
            <span>
              <Kbd>1</Kbd> <Kbd>2</Kbd> <Kbd>3</Kbd> Keep 10/15/30s
            </span>
            <span>
              <Kbd>Q</Kbd>/<Kbd>E</Kbd> Trim
            </span>
            <span>
              <Kbd>Enter</Kbd> Copy
            </span>
            <span>
              <Kbd>Ctrl+Z</Kbd> Undo
            </span>
          </div>
          {position >= 0 && (
            <div className="flex items-center gap-1">
              <button
                onClick={() => onGoToClip(position - 1)}
                disabled={backDisabled || position === 0}
                className={ui.button.icon}
                title="Newer clip (P)"
                aria-label="Newer clip"
              >
                <ChevronLeft className="h-3.5 w-3.5" />
              </button>
              <span className="min-w-14 text-center font-mono text-zinc-300">
                {position + 1} / {clipCount}
              </span>
              <button
                onClick={() => onGoToClip(position + 1)}
                disabled={backDisabled || position >= clipCount - 1}
                className={ui.button.icon}
                title="Older clip (N)"
                aria-label="Older clip"
              >
                <ChevronRight className="h-3.5 w-3.5" />
              </button>
              <button
                onClick={onDeleteClip}
                disabled={backDisabled}
                className={cx(ui.button.iconDanger, "ml-1")}
                title="Move this clip to the Recycle Bin and open the next one (Shift+Delete). Ctrl+Z brings it back"
                aria-label="Delete this clip and open the next one"
              >
                <Trash2 className="h-3.5 w-3.5" />
              </button>
            </div>
          )}
        </div>
      </header>
    );
  }
);

EditorHeader.displayName = "EditorHeader";
