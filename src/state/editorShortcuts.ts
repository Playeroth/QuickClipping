import { findTrimTargetIndex, type EditorAction, type TimelineItem } from "./editorReducer";

export type EditorDragKind = "playhead" | "trim-start" | "trim-end" | "slide" | null;

export interface ShortcutKeyInput {
  key: string;
  code: string;
  ctrlKey: boolean;
  metaKey: boolean;
  shiftKey: boolean;
  altKey: boolean;
}

export interface EditorShortcutContext {
  dragKind: EditorDragKind;
  currentTime: number;
  clips: TimelineItem[];
  selectedIndex: number | null;
  allowBlankTarget: boolean;
}

export type EditorShortcutOutcome =
  | { kind: "togglePlay" }
  | { kind: "preventOnly" }
  | {
      kind: "dispatch";
      action: EditorAction;
      resetAllowBlankTarget?: boolean;
      enableAutoSelect?: boolean;
    };

/**
 * Resolves an editor keyboard shortcut into its action.
 * Blocks all shortcuts during trim-handle drags (which hold uncommitted clip bounds),
 * while allowing timeline editing shortcuts (S, W, Q, E, D/Del, Ctrl+Z) while holding
 * the playhead so users can scrub and edit smoothly. Space stays blocked during playhead
 * drag to avoid conflicting with the mouseup `wasPlaying` resume.
 */
export function resolveEditorShortcut(
  e: ShortcutKeyInput,
  ctx: EditorShortcutContext
): EditorShortcutOutcome | null {
  const { dragKind, currentTime: curTime, clips: curClips, selectedIndex: curSel, allowBlankTarget } = ctx;

  if (dragKind !== null && dragKind !== "playhead") {
    return null;
  }

  if (e.code === "Space") {
    return dragKind === null ? { kind: "togglePlay" } : null;
  }

  const lower = e.key.toLowerCase();
  const noModifiers = !e.ctrlKey && !e.metaKey && !e.altKey;

  if (lower === "w" && noModifiers) {
    return {
      kind: "dispatch",
      action: { type: "SPLIT_AT", time: curTime },
      resetAllowBlankTarget: true,
    };
  }

  if (lower === "s" && noModifiers) {
    return {
      kind: "dispatch",
      action: { type: "DELETE_ALL_BLANKS" },
      resetAllowBlankTarget: true,
    };
  }

  const isTrimStart = lower === "q" || lower === "i";
  if ((isTrimStart || lower === "e" || lower === "o") && noModifiers) {
    const side = isTrimStart ? "start" : "end";
    const clipIdx = findTrimTargetIndex(curClips, curTime, side, allowBlankTarget);
    if (clipIdx < 0) {
      return { kind: "preventOnly" };
    }
    return {
      kind: "dispatch",
      action: {
        type: isTrimStart ? "TRIM_CLIP_START" : "TRIM_CLIP_END",
        index: clipIdx,
        value: curTime,
      },
    };
  }

  if (lower === "z" && (e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey) {
    return {
      kind: "dispatch",
      action: { type: "UNDO" },
    };
  }

  if (
    (e.key === "Delete" || e.key === "Backspace" || (lower === "d" && noModifiers)) &&
    curSel !== null
  ) {
    const targetClip = curClips[curSel];
    const canDeleteTarget =
      Boolean(targetClip) &&
      (targetClip.kind === "blank" || curClips.filter((c) => c.kind === "clip").length > 1);
    if (canDeleteTarget) {
      return {
        kind: "dispatch",
        action: { type: "DELETE_CLIP", index: curSel },
        resetAllowBlankTarget: true,
        enableAutoSelect: true,
      };
    }
  }

  return null;
}
