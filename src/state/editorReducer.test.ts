import { describe, expect, it } from "vitest";
import {
  buildRippleLayout,
  createInitialEditorState,
  editorReducer,
  findPlayheadTargetIndex,
  findTrimTargetIndex,
  getKeptDuration,
  getPlayableBounds,
  getTrimBounds,
  sourceToVisualTime,
  visualToSourceTime,
  windowAround,
} from "./editorReducer";

describe("editorReducer", () => {
  it("keeps undo steps inside the real duration once it is known", () => {
    let state = createInitialEditorState(30.4);
    state = editorReducer(state, { type: "SPLIT_AT", time: 10 });
    state = editorReducer(state, { type: "SYNC_DURATION", totalDuration: 30 });
    state = editorReducer(state, { type: "UNDO" });
    expect(state.clips).toEqual([{ kind: "clip", start: 0, end: 30 }]);
    expect(state.timeline.trimEnd).toBe(30);
  });

  it("trims the segment on the right side of a split", () => {
    let state = createInitialEditorState(20);
    state = editorReducer(state, { type: "SPLIT_AT", time: 10 });
    expect(findTrimTargetIndex(state.clips, 10, "start", false)).toBe(1);
    expect(findTrimTargetIndex(state.clips, 10, "end", false)).toBe(0);
    expect(findTrimTargetIndex(state.clips, 0, "end", false)).toBe(-1);
    expect(findTrimTargetIndex(state.clips, 20, "end", false)).toBe(1);
  });

  it("turns deleted clips into selectable blank spaces and removes blanks individually or via DELETE_ALL_BLANKS", () => {
    let state = createInitialEditorState(30);
    state = editorReducer(state, { type: "SPLIT_AT", time: 10 });
    state = editorReducer(state, { type: "SPLIT_AT", time: 20 });

    expect(state.clips).toEqual([
      { kind: "clip", start: 0, end: 10 },
      { kind: "clip", start: 10, end: 20 },
      { kind: "clip", start: 20, end: 30 },
    ]);

    // Trim the second clip inward — trimmed region becomes a selectable blank space
    state = editorReducer(state, { type: "TRIM_CLIP_START", index: 1, value: 12 });
    expect(state.clips[1]).toEqual({ kind: "blank", start: 10, end: 12 });
    expect(state.clips[2]).toEqual({ kind: "clip", start: 12, end: 20 });
    expect(getKeptDuration(state.timeline)).toBeCloseTo(28, 2);

    // Deleting the trimmed middle clip merges its blank with the adjacent blank space
    state = editorReducer(state, { type: "DELETE_CLIP", index: 2 });
    expect(state.clips).toHaveLength(3);
    expect(state.clips[1]).toEqual({ kind: "blank", start: 10, end: 20 });
    expect(getKeptDuration(state.timeline)).toBeCloseTo(20, 2);

    // Deleting that selected blank space snaps later clip back
    state = editorReducer(state, { type: "DELETE_CLIP", index: 1 });
    expect(state.clips).toEqual([
      { kind: "clip", start: 0, end: 10 },
      { kind: "clip", start: 20, end: 30 },
    ]);

    // Undo restores the blank space; DELETE_ALL_BLANKS removes all blanks at once
    state = editorReducer(state, { type: "UNDO" });
    expect(state.clips[1].kind).toBe("blank");
    state = editorReducer(state, { type: "DELETE_ALL_BLANKS" });
    expect(state.clips).toHaveLength(2);
    expect(state.clips.every((c) => c.kind === "clip")).toBe(true);

    // Cannot delete the last remaining clip
    const single = createInitialEditorState(10);
    expect(editorReducer(single, { type: "DELETE_CLIP", index: 0 }).clips).toHaveLength(1);
  });

  it("derives EditTimeline cuts cleanly from blank spaces", () => {
    let state = createInitialEditorState(20);
    state = editorReducer(state, { type: "ADD_CUT", range: { start: 4, end: 8 } });
    state = editorReducer(state, { type: "ADD_CUT", range: { start: 7, end: 11 } });
    expect(state.timeline.cuts).toEqual([{ start: 4, end: 11 }]);

    state = editorReducer(state, { type: "TRIM_CLIP_START", index: 0, value: 2 });
    expect(state.timeline.trimStart).toBeCloseTo(2, 2);
    expect(getKeptDuration(state.timeline)).toBeCloseTo(11, 2);
  });

  it("snaps clips after deleting blanks and round-trips visual/source time", () => {
    let state = createInitialEditorState(30);
    state = editorReducer(state, { type: "SPLIT_AT", time: 10 });
    state = editorReducer(state, { type: "SPLIT_AT", time: 20 });
    state = editorReducer(state, { type: "DELETE_CLIP", index: 1 });
    state = editorReducer(state, { type: "DELETE_ALL_BLANKS" });

    const layout = buildRippleLayout(state.clips);
    expect(layout.keptSegments).toHaveLength(2);
    expect(layout.keptSegments[0]).toMatchObject({ kind: "clip", visualStart: 0, visualEnd: 10 });
    expect(layout.keptSegments[1]).toMatchObject({ kind: "clip", visualStart: 10, visualEnd: 20 });
    expect(layout.totalVisualDuration).toBeCloseTo(20, 2);

    expect(sourceToVisualTime(25, layout)).toBeCloseTo(15, 2);
    expect(visualToSourceTime(15, layout)).toBeCloseTo(25, 2);
  });

  it("targets blank spaces with the playhead only when allowBlanks is true", () => {
    let state = createInitialEditorState(30);
    state = editorReducer(state, { type: "SPLIT_AT", time: 10 });
    state = editorReducer(state, { type: "SPLIT_AT", time: 20 });
    state = editorReducer(state, { type: "DELETE_CLIP", index: 1 });

    // Without explicitly clicking a blank, playhead targets clips and skips blanks
    expect(findPlayheadTargetIndex(state.clips, 5, false)).toBe(0);
    expect(findPlayheadTargetIndex(state.clips, 15, false)).toBeNull();
    expect(findPlayheadTargetIndex(state.clips, 25, false)).toBe(2);

    // After explicitly clicking a blank, playhead can target blank spaces too
    expect(findPlayheadTargetIndex(state.clips, 5, true)).toBe(0);
    expect(findPlayheadTargetIndex(state.clips, 15, true)).toBe(1);
    expect(findPlayheadTargetIndex(state.clips, 25, true)).toBe(2);
    expect(findPlayheadTargetIndex(state.clips, -1, true)).toBeNull();
  });

  it("syncs final duration after a reserved save while preserving prior edits", () => {
    let state = createInitialEditorState(30.4);
    state = editorReducer(state, { type: "SPLIT_AT", time: 10 });
    state = editorReducer(state, { type: "DELETE_CLIP", index: 0 });
    expect(state.clips).toEqual([
      { kind: "blank", start: 0, end: 10 },
      { kind: "clip", start: 10, end: 30.4 },
    ]);

    state = editorReducer(state, { type: "SYNC_DURATION", totalDuration: 30.0 });
    expect(state.totalDuration).toBeCloseTo(30.0, 2);
    expect(state.clips).toEqual([
      { kind: "blank", start: 0, end: 10 },
      { kind: "clip", start: 10, end: 30.0 },
    ]);

    // Shrinking past the only remaining clip falls back to a full clip instead of a blank-only timeline
    const selectedTail = editorReducer(state, { type: "SELECT_CLIP", index: 1 });
    const shrunk = editorReducer(selectedTail, { type: "SYNC_DURATION", totalDuration: 9.5 });
    expect(shrunk.clips).toEqual([{ kind: "clip", start: 0, end: 9.5 }]);
    expect(shrunk.selectedIndex).toBe(0);
  });

  it("keeps timeline reference stable on SELECT_CLIP and cleanly resets on RESET_CLIP", () => {
    let state = createInitialEditorState(20);
    state = editorReducer(state, { type: "SPLIT_AT", time: 10 });
    const prevTimeline = state.timeline;
    const prevClips = state.clips;

    // Selecting the same index returns the exact state reference
    expect(editorReducer(state, { type: "SELECT_CLIP", index: state.selectedIndex })).toBe(state);

    // Selecting another segment preserves clips & timeline references
    const selected = editorReducer(state, { type: "SELECT_CLIP", index: 0 });
    expect(selected.selectedIndex).toBe(0);
    expect(selected.timeline).toBe(prevTimeline);
    expect(selected.clips).toBe(prevClips);

    // RESET_CLIP produces a single clean clip with empty history
    const reset = editorReducer(selected, { type: "RESET_CLIP", totalDuration: 12.5 });
    expect(reset.totalDuration).toBeCloseTo(12.5, 2);
    expect(reset.clips).toEqual([{ kind: "clip", start: 0, end: 12.5 }]);
    expect(reset.selectedIndex).toBe(0);
    expect(reset.history).toEqual([]);
  });

  it("excludes leading and trailing blanks from playable bounds while keeping middle blanks traversable", () => {
    expect(
      getPlayableBounds(
        [
          { kind: "blank", start: 0, end: 81.8 },
          { kind: "clip", start: 81.8, end: 149.7 },
        ],
        0,
        149.7
      )
    ).toEqual({ start: 81.8, end: 149.7 });

    expect(
      getPlayableBounds(
        [
          { kind: "blank", start: 0, end: 10 },
          { kind: "clip", start: 10, end: 25 },
          { kind: "blank", start: 25, end: 40 },
          { kind: "clip", start: 40, end: 60 },
          { kind: "blank", start: 60, end: 80 },
        ],
        0,
        80
      )
    ).toEqual({ start: 10, end: 60 });

    expect(
      getPlayableBounds([{ kind: "blank", start: 0, end: 30 }], 5, 25)
    ).toEqual({ start: 5, end: 25 });
  });

  it("keeps getTrimBounds ordered for blanks shorter than MIN_SPAN", () => {
    const items = [
      { kind: "clip" as const, start: 0, end: 10 },
      { kind: "blank" as const, start: 10, end: 10.05 },
      { kind: "clip" as const, start: 10.05, end: 20 },
    ];
    const startBounds = getTrimBounds(items, 20, 1, "start");
    const endBounds = getTrimBounds(items, 20, 1, "end");
    expect(startBounds.min).toBeLessThanOrEqual(startBounds.max);
    expect(endBounds.min).toBeLessThanOrEqual(endBounds.max);
    expect(endBounds.max).toBeCloseTo(10.05, 5);
  });
});

describe("one-key keep window", () => {
  const keep = (s: ReturnType<typeof createInitialEditorState>, start: number, end: number) =>
    editorReducer(s, { type: "KEEP_WINDOW", start, end });

  it("places two thirds before the playhead and stays inside the clip", () => {
    expect(windowAround(60, 15, 120)).toEqual({ start: 50, end: 65 });
    expect(windowAround(2, 15, 120)).toEqual({ start: 0, end: 15 });
    expect(windowAround(119, 15, 120)).toEqual({ start: 105, end: 120 });
    expect(windowAround(3, 15, 8)).toEqual({ start: 0, end: 8 });
  });

  it("keeps only the window, can move or grow, and undoes in one step", () => {
    const initial = createInitialEditorState(120);
    const first = keep(initial, 50, 65);
    expect(getKeptDuration(first.timeline)).toBeCloseTo(15);
    expect(first.clips[first.selectedIndex ?? -1].kind).toBe("clip");

    const moved = keep(first, 80, 110);
    expect([moved.timeline.trimStart, moved.timeline.trimEnd]).toEqual([80, 110]);
    expect(editorReducer(moved, { type: "UNDO" }).timeline).toEqual(first.timeline);
  });

  it("keeps cuts already made inside the window", () => {
    let s = createInitialEditorState(120);
    s = editorReducer(s, { type: "ADD_CUT", range: { start: 55, end: 58 } });
    s = keep(s, 50, 65);
    expect(s.timeline.cuts).toEqual([{ start: 55, end: 58 }]);
    expect(getKeptDuration(s.timeline)).toBeCloseTo(12);
  });

  it("grows again after a split, and leaves no empty undo step", () => {
    let s = editorReducer(createInitialEditorState(120), { type: "SPLIT_AT", time: 60 });
    s = keep(keep(s, 50, 60), 40, 70);
    expect(getKeptDuration(s.timeline)).toBeCloseTo(30);
    expect(keep(s, 40, 70)).toBe(s);
  });

  it("records a whole drag as a single undo step", () => {
    const start = keep(createInitialEditorState(120), 50, 65);
    let s = editorReducer(start, { type: "KEEP_WINDOW", start: 51, end: 66 });
    s = editorReducer(s, { type: "KEEP_WINDOW", start: 70, end: 85, record: false });
    expect(s.timeline.trimStart).toBe(70);
    expect(editorReducer(s, { type: "UNDO" }).timeline).toEqual(start.timeline);
  });
});
