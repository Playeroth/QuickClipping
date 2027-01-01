import React from "react";
import { ArrowLeft } from "lucide-react";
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
}

export const EditorHeader: React.FC<EditorHeaderProps> = React.memo(
  ({ fileName, width, height, fps, backHotkey, onBack, backDisabled }) => {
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

        <div className="flex items-center gap-2 text-[11px] text-zinc-400">
          <span>
            <Kbd>Space</Kbd> Play
          </span>
          <span>
            <Kbd>←</Kbd>/<Kbd>→</Kbd> Seek
          </span>
          <span>
            <Kbd>W</Kbd> Split
          </span>
          <span>
            <Kbd>D</Kbd> Delete
          </span>
          <span>
            <Kbd>S</Kbd> Close gaps
          </span>
          <span>
            <Kbd>Q</Kbd>/<Kbd>E</Kbd> Trim
          </span>
          <span>
            <Kbd>Ctrl+Z</Kbd> Undo
          </span>
        </div>
      </header>
    );
  }
);

EditorHeader.displayName = "EditorHeader";
