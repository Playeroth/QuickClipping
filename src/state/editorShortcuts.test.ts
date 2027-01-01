import { describe, expect, it } from "vitest";
import { resolveEditorShortcut } from "./editorShortcuts";
import type { TimelineItem } from "./editorReducer";

const baseClips: TimelineItem[] = [
  { kind: "clip", start: 0, end: 10 },
  { kind: "blank", start: 10, end: 20 },
  { kind: "clip", start: 20, end: 30 },
];

const keyEvent = (
  key: string,
  overrides: Partial<{
    code: string;
    ctrlKey: boolean;
    metaKey: boolean;
    shiftKey: boolean;
    altKey: boolean;
  }> = {}
) => ({
  key,
  code: overrides.code ?? (key === " " ? "Space" : `Key${key.toUpperCase()}`),
  ctrlKey: overrides.ctrlKey ?? false,
  metaKey: overrides.metaKey ?? false,
  shiftKey: overrides.shiftKey ?? false,
  altKey: overrides.altKey ?? false,
});

describe("resolveEditorShortcut", () => {
  it("allows pressing S to delete all blanks while holding the playhead", () => {
    const result = resolveEditorShortcut(keyEvent("s"), {
      dragKind: "playhead",
      currentTime: 15,
      clips: baseClips,
      selectedIndex: 0,
      allowBlankTarget: false,
    });
    expect(result).toEqual({
      kind: "dispatch",
      action: { type: "DELETE_ALL_BLANKS" },
      resetAllowBlankTarget: true,
    });
  });

  it("allows W, Q, E, D, and Ctrl+Z while holding the playhead", () => {
    const ctx = {
      dragKind: "playhead" as const,
      currentTime: 5,
      clips: baseClips,
      selectedIndex: 0,
      allowBlankTarget: false,
    };

    expect(resolveEditorShortcut(keyEvent("w"), ctx)).toEqual({
      kind: "dispatch",
      action: { type: "SPLIT_AT", time: 5 },
      resetAllowBlankTarget: true,
    });
    expect(resolveEditorShortcut(keyEvent("q"), ctx)).toEqual({
      kind: "dispatch",
      action: { type: "TRIM_CLIP_START", index: 0, value: 5 },
    });
    expect(resolveEditorShortcut(keyEvent("e"), ctx)).toEqual({
      kind: "dispatch",
      action: { type: "TRIM_CLIP_END", index: 0, value: 5 },
    });
    expect(resolveEditorShortcut(keyEvent("d"), ctx)).toEqual({
      kind: "dispatch",
      action: { type: "DELETE_CLIP", index: 0 },
      resetAllowBlankTarget: true,
      enableAutoSelect: true,
    });
    expect(resolveEditorShortcut(keyEvent("z", { ctrlKey: true }), ctx)).toEqual({
      kind: "dispatch",
      action: { type: "UNDO" },
    });
  });

  it("blocks Space while holding the playhead so mouseup wasPlaying stays consistent", () => {
    const result = resolveEditorShortcut(keyEvent(" ", { code: "Space" }), {
      dragKind: "playhead",
      currentTime: 5,
      clips: baseClips,
      selectedIndex: 0,
      allowBlankTarget: false,
    });
    expect(result).toBeNull();
  });

  it("blocks all shortcuts while dragging a trim handle", () => {
    for (const dragKind of ["trim-start", "trim-end"] as const) {
      for (const ev of [
        keyEvent("s"),
        keyEvent("w"),
        keyEvent("q"),
        keyEvent("e"),
        keyEvent("d"),
        keyEvent("z", { ctrlKey: true }),
        keyEvent(" ", { code: "Space" }),
      ]) {
        expect(
          resolveEditorShortcut(ev, {
            dragKind,
            currentTime: 5,
            clips: baseClips,
            selectedIndex: 0,
            allowBlankTarget: false,
          })
        ).toBeNull();
      }
    }
  });

  it("allows Space when not dragging", () => {
    expect(
      resolveEditorShortcut(keyEvent(" ", { code: "Space" }), {
        dragKind: null,
        currentTime: 5,
        clips: baseClips,
        selectedIndex: 0,
        allowBlankTarget: false,
      })
    ).toEqual({ kind: "togglePlay" });
  });
});
