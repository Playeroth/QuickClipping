import type { EditTimeline, TimeRange } from "../types/ipc";

export interface TimelineItem {
  kind: "clip" | "blank";
  start: number;
  end: number;
}

export interface EditorSnapshot {
  clips: TimelineItem[];
  selectedIndex: number | null;
}

export interface EditorState {
  totalDuration: number;
  clips: TimelineItem[];
  selectedIndex: number | null;
  /** Derived EditTimeline passed to Rust export & useMultiTrackPlayer */
  timeline: EditTimeline;
  history: EditorSnapshot[];
}

export type EditorAction =
  | { type: "SELECT_CLIP"; index: number | null }
  | { type: "TRIM_CLIP_START"; index: number; value: number }
  | { type: "TRIM_CLIP_END"; index: number; value: number }
  | { type: "DELETE_CLIP"; index: number }
  | { type: "DELETE_ALL_BLANKS" }
  | { type: "SPLIT_AT"; time: number }
  | { type: "ADD_CUT"; range: TimeRange }
  /** Keeps only `[start, end]`. `record: false` skips the undo step (live drag updates). */
  | { type: "KEEP_WINDOW"; start: number; end: number; record?: boolean }
  | { type: "SYNC_DURATION"; totalDuration: number }
  | { type: "RESET_CLIP"; totalDuration: number }
  | { type: "UNDO" };

const MIN_SPAN = 0.1;

/** Computes valid `[min, max]` trim bounds for either edge of a timeline item. */
export function getTrimBounds(
  clips: TimelineItem[],
  totalDuration: number,
  index: number,
  edge: "start" | "end"
): { min: number; max: number } {
  const target = clips[index];
  if (!target) return { min: 0, max: totalDuration };

  if (edge === "start") {
    const prevIsBlank = target.kind === "clip" && index > 0 && clips[index - 1].kind === "blank";
    const min = prevIsBlank
      ? clips[index - 1].start
      : index === 0
        ? 0
        : clips[index - 1].end;
    const minKeep = Math.min(MIN_SPAN, Math.max(0, target.end - target.start));
    const max = Math.max(min, target.end - minKeep);
    return { min, max };
  }

  const nextIsBlank =
    target.kind === "clip" && index < clips.length - 1 && clips[index + 1].kind === "blank";
  const max = nextIsBlank
    ? clips[index + 1].end
    : index === clips.length - 1
      ? totalDuration
      : clips[index + 1].start;
  const minKeep = Math.min(MIN_SPAN, Math.max(0, target.end - target.start));
  const min = Math.min(max, target.start + minKeep);
  return { min, max };
}

function normalizeItems(items: TimelineItem[]): TimelineItem[] {
  const out: TimelineItem[] = [];
  for (const item of items) {
    if (item.end - item.start < 0.02) continue;
    const prev = out[out.length - 1];
    if (prev && prev.kind === "blank" && item.kind === "blank") {
      prev.end = Math.max(prev.end, item.end);
    } else {
      out.push({ ...item });
    }
  }
  return out;
}

function deriveTimeline(totalDuration: number, items: TimelineItem[]): EditTimeline {
  const clips = items.filter((it) => it.kind === "clip");
  if (clips.length === 0) {
    return { totalDuration, trimStart: 0, trimEnd: totalDuration, cuts: [] };
  }
  const trimStart = clips[0].start;
  const trimEnd = clips[clips.length - 1].end;
  const cuts: TimeRange[] = [];
  for (let i = 0; i < clips.length - 1; i++) {
    const gapStart = clips[i].end;
    const gapEnd = clips[i + 1].start;
    if (gapEnd - gapStart >= 0.02) {
      cuts.push({ start: gapStart, end: gapEnd });
    }
  }
  return { totalDuration, trimStart, trimEnd, cuts };
}

function withDerived(
  totalDuration: number,
  clips: TimelineItem[],
  selectedIndex: number | null,
  history: EditorSnapshot[]
): EditorState {
  const normalized = normalizeItems(clips);
  const clampedSel =
    selectedIndex !== null && selectedIndex >= 0 && selectedIndex < normalized.length
      ? selectedIndex
      : null;
  return {
    totalDuration,
    clips: normalized,
    selectedIndex: clampedSel,
    timeline: deriveTimeline(totalDuration, normalized),
    history,
  };
}

export function createInitialEditorState(totalDuration: number): EditorState {
  const dur = Math.max(0.1, totalDuration);
  const clips: TimelineItem[] = [{ kind: "clip", start: 0, end: dur }];
  return withDerived(dur, clips, 0, []);
}

export function mergeRanges(ranges: TimeRange[], minBound: number, maxBound: number): TimeRange[] {
  const clamped = ranges
    .map((r) => ({
      start: Math.max(minBound, Math.min(maxBound, r.start)),
      end: Math.max(minBound, Math.min(maxBound, r.end)),
    }))
    .filter((r) => r.end - r.start >= 0.05)
    .sort((a, b) => a.start - b.start);

  const merged: TimeRange[] = [];
  for (const r of clamped) {
    const last = merged[merged.length - 1];
    if (last && r.start <= last.end + 0.02) {
      last.end = Math.max(last.end, r.end);
    } else {
      merged.push({ ...r });
    }
  }
  return merged;
}

export function getKeptDuration(timeline: EditTimeline): number {
  const merged = mergeRanges(timeline.cuts, timeline.trimStart, timeline.trimEnd);
  const cutSum = merged.reduce((acc, c) => acc + (c.end - c.start), 0);
  return Math.max(0, timeline.trimEnd - timeline.trimStart - cutSum);
}

export interface RippleSegment {
  index: number;
  kind: "clip" | "blank";
  range: TimeRange;
  visualStart: number;
  visualEnd: number;
}

export interface RippleLayout {
  keptSegments: RippleSegment[];
  keptDuration: number;
  totalVisualDuration: number;
}

/**
 * Builds the visual timeline from independent clips and explicit selectable blank spaces.
 * Deleting a clip turns it into a blank space; deleting a blank (or pressing S) snaps later clips back.
 */
export function buildRippleLayout(clips: TimelineItem[]): RippleLayout {
  let cursor = 0;
  const keptSegments: RippleSegment[] = clips.map((item, index) => {
    const dur = Math.max(0, item.end - item.start);
    const seg: RippleSegment = {
      index,
      kind: item.kind,
      range: { start: item.start, end: item.end },
      visualStart: cursor,
      visualEnd: cursor + dur,
    };
    cursor += dur;
    return seg;
  });

  const keptDuration = Math.max(0, cursor);
  const totalVisualDuration = Math.max(0.1, keptDuration);
  return { keptSegments, keptDuration, totalVisualDuration };
}

/** Maps a source-video timestamp to its position on the ripple-snapped visual timeline. */
export function sourceToVisualTime(sourceTime: number, layout: RippleLayout): number {
  for (const seg of layout.keptSegments) {
    if (sourceTime <= seg.range.start) {
      return seg.visualStart;
    }
    if (sourceTime <= seg.range.end) {
      return seg.visualStart + (sourceTime - seg.range.start);
    }
  }
  return layout.keptDuration;
}

/** Maps a click/drag position on the ripple-snapped visual timeline back to source-video time. */
export function visualToSourceTime(visualTime: number, layout: RippleLayout): number {
  const v = Math.max(0, Math.min(layout.keptDuration, visualTime));
  for (const seg of layout.keptSegments) {
    if (v <= seg.visualEnd) {
      return seg.range.start + (v - seg.visualStart);
    }
  }
  const last = layout.keptSegments[layout.keptSegments.length - 1];
  return last ? last.range.end : 0;
}

/**
 * Finds the timeline item index the playhead should target at `time`.
 * Blank spaces are skipped unless `allowBlanks` is true (after explicitly clicking a blank).
 */
/**
 * Finds the segment that Q (edge "start") or E (edge "end") trims. Exactly on a split, Q acts on
 * the segment that starts there and E on the one that ends there, so neither leaves a sliver.
 */
export function findTrimTargetIndex(
  clips: TimelineItem[],
  time: number,
  edge: "start" | "end",
  allowBlanks: boolean
): number {
  return clips.findIndex(
    (c) =>
      (c.kind === "clip" || allowBlanks) &&
      (edge === "start" ? time >= c.start && time < c.end : time > c.start && time <= c.end)
  );
}

export function findPlayheadTargetIndex(
  clips: TimelineItem[],
  time: number,
  allowBlanks: boolean
): number | null {
  const idx = clips.findIndex(
    (c, i) => time >= c.start && (time < c.end || i === clips.length - 1)
  );
  if (idx < 0) return null;
  if (clips[idx].kind === "blank" && !allowBlanks) return null;
  return idx;
}

/**
 * Returns the outer playable `[start, end]` range spanning from the first real video clip
 * to the last real video clip. Leading and trailing blank regions are excluded so the
 * playhead stops at the clip edges, while blanks between two clips stay traversable.
 */
export function getPlayableBounds(
  clips: TimelineItem[],
  fallbackStart: number,
  fallbackEnd: number
): { start: number; end: number } {
  const firstClip = clips.find((c) => c.kind === "clip");
  let lastClip: TimelineItem | undefined;
  for (let i = clips.length - 1; i >= 0; i--) {
    if (clips[i].kind === "clip") {
      lastClip = clips[i];
      break;
    }
  }
  if (!firstClip || !lastClip) {
    return { start: fallbackStart, end: fallbackEnd };
  }
  return { start: firstClip.start, end: lastClip.end };
}

function pushHistory(state: EditorState): EditorSnapshot[] {
  const next = [
    ...state.history,
    {
      clips: state.clips.map((c) => ({ ...c })),
      selectedIndex: state.selectedIndex,
    },
  ];
  return next.slice(-40);
}

/**
 * Window of `length` seconds around `time`. Two thirds go before it, because people stop the
 * playhead right after the moment they want. Shifts to stay inside the clip.
 */
export function windowAround(
  time: number,
  length: number,
  totalDuration: number
): { start: number; end: number } {
  const len = Math.min(length, totalDuration);
  const start = Math.max(0, Math.min(totalDuration - len, time - (len * 2) / 3));
  return { start, end: start + len };
}

function subtractCutFromClips(clips: TimelineItem[], cut: TimeRange): TimelineItem[] {
  const out: TimelineItem[] = [];
  for (const c of clips) {
    if (c.kind === "blank" || cut.end <= c.start + 0.02 || cut.start >= c.end - 0.02) {
      out.push(c);
    } else {
      if (cut.start - c.start >= MIN_SPAN) {
        out.push({ kind: "clip", start: c.start, end: cut.start });
      }
      const bStart = Math.max(c.start, cut.start);
      const bEnd = Math.min(c.end, cut.end);
      if (bEnd - bStart >= 0.02) {
        out.push({ kind: "blank", start: bStart, end: bEnd });
      }
      if (c.end - cut.end >= MIN_SPAN) {
        out.push({ kind: "clip", start: cut.end, end: c.end });
      }
    }
  }
  return normalizeItems(out);
}

export function editorReducer(state: EditorState, action: EditorAction): EditorState {
  switch (action.type) {
    case "SELECT_CLIP": {
      const clampedSel =
        action.index !== null && action.index >= 0 && action.index < state.clips.length
          ? action.index
          : null;
      if (clampedSel === state.selectedIndex) return state;
      return { ...state, selectedIndex: clampedSel };
    }

    case "TRIM_CLIP_START": {
      const idx = action.index;
      if (idx < 0 || idx >= state.clips.length) return state;
      const target = state.clips[idx];
      const { min: minBound, max: maxBound } = getTrimBounds(
        state.clips,
        state.totalDuration,
        idx,
        "start"
      );
      const nextStart = Math.max(minBound, Math.min(maxBound, action.value));
      if (Math.abs(nextStart - target.start) < 0.001) return state;

      if (target.kind === "blank") {
        const nextClips = state.clips.map((c, i) => (i === idx ? { ...c, start: nextStart } : c));
        return withDerived(state.totalDuration, nextClips, state.selectedIndex, pushHistory(state));
      }

      let rawNext: TimelineItem[];
      if (nextStart > target.start) {
        // Shortening inward turns the trimmed portion into a selectable blank space
        rawNext = [
          ...state.clips.slice(0, idx),
          { kind: "blank", start: target.start, end: nextStart },
          { kind: "clip", start: nextStart, end: target.end },
          ...state.clips.slice(idx + 1),
        ];
      } else {
        // Expanding outward reclaims space from the adjacent left blank
        rawNext = state.clips.map((c, i) => {
          if (i === idx - 1 && c.kind === "blank") return { ...c, end: nextStart };
          if (i === idx) return { ...c, start: nextStart };
          return c;
        });
      }
      const normalized = normalizeItems(rawNext);
      const nextSel = normalized.findIndex(
        (c) => c.kind === "clip" && Math.abs(c.start - nextStart) < 0.001 && Math.abs(c.end - target.end) < 0.001
      );
      return withDerived(
        state.totalDuration,
        normalized,
        nextSel >= 0 ? nextSel : state.selectedIndex,
        pushHistory(state)
      );
    }

    case "TRIM_CLIP_END": {
      const idx = action.index;
      if (idx < 0 || idx >= state.clips.length) return state;
      const target = state.clips[idx];
      const { min: minBound, max: maxBound } = getTrimBounds(
        state.clips,
        state.totalDuration,
        idx,
        "end"
      );
      const nextEnd = Math.max(minBound, Math.min(maxBound, action.value));
      if (Math.abs(nextEnd - target.end) < 0.001) return state;

      if (target.kind === "blank") {
        const nextClips = state.clips.map((c, i) => (i === idx ? { ...c, end: nextEnd } : c));
        return withDerived(state.totalDuration, nextClips, state.selectedIndex, pushHistory(state));
      }

      let rawNext: TimelineItem[];
      if (nextEnd < target.end) {
        // Shortening inward turns the trimmed portion into a selectable blank space
        rawNext = [
          ...state.clips.slice(0, idx),
          { kind: "clip", start: target.start, end: nextEnd },
          { kind: "blank", start: nextEnd, end: target.end },
          ...state.clips.slice(idx + 1),
        ];
      } else {
        // Expanding outward reclaims space from the adjacent right blank
        rawNext = state.clips.map((c, i) => {
          if (i === idx) return { ...c, end: nextEnd };
          if (i === idx + 1 && c.kind === "blank") return { ...c, start: nextEnd };
          return c;
        });
      }
      const normalized = normalizeItems(rawNext);
      const nextSel = normalized.findIndex(
        (c) => c.kind === "clip" && Math.abs(c.start - target.start) < 0.001 && Math.abs(c.end - nextEnd) < 0.001
      );
      return withDerived(
        state.totalDuration,
        normalized,
        nextSel >= 0 ? nextSel : state.selectedIndex,
        pushHistory(state)
      );
    }

    case "DELETE_CLIP": {
      const idx = action.index;
      if (idx < 0 || idx >= state.clips.length) return state;
      const target = state.clips[idx];
      if (target.kind === "blank") {
        const nextClips = state.clips.filter((_, i) => i !== idx);
        const nextSel = nextClips.length > 0 ? Math.min(idx, nextClips.length - 1) : null;
        return withDerived(state.totalDuration, nextClips, nextSel, pushHistory(state));
      }
      const clipCount = state.clips.filter((c) => c.kind === "clip").length;
      if (clipCount <= 1) return state;
      const nextClips = state.clips.map((c, i) =>
        i === idx ? { ...c, kind: "blank" as const } : c
      );
      return withDerived(state.totalDuration, nextClips, null, pushHistory(state));
    }

    case "DELETE_ALL_BLANKS": {
      if (!state.clips.some((c) => c.kind === "blank")) return state;
      const selected =
        state.selectedIndex !== null ? state.clips[state.selectedIndex] ?? null : null;
      const nextClips = state.clips.filter((c) => c.kind === "clip");
      const nextSel =
        selected && selected.kind === "clip"
          ? nextClips.findIndex((c) => c.start === selected.start && c.end === selected.end)
          : null;
      return withDerived(
        state.totalDuration,
        nextClips,
        nextSel !== null && nextSel >= 0 ? nextSel : null,
        pushHistory(state)
      );
    }

    case "SPLIT_AT": {
      const t = action.time;
      const idx = state.clips.findIndex(
        (c) => c.kind === "clip" && t > c.start + 0.08 && t < c.end - 0.08
      );
      if (idx < 0) return state;
      const target = state.clips[idx];
      const nextClips: TimelineItem[] = [
        ...state.clips.slice(0, idx),
        { kind: "clip", start: target.start, end: t },
        { kind: "clip", start: t, end: target.end },
        ...state.clips.slice(idx + 1),
      ];
      return withDerived(state.totalDuration, nextClips, idx + 1, pushHistory(state));
    }

    case "ADD_CUT": {
      const nextClips = subtractCutFromClips(state.clips, action.range);
      if (nextClips.filter((c) => c.kind === "clip").length === 0) return state;
      return withDerived(
        state.totalDuration,
        nextClips,
        state.selectedIndex !== null ? Math.min(state.selectedIndex, nextClips.length - 1) : null,
        pushHistory(state)
      );
    }

    case "KEEP_WINDOW": {
      const dur = state.totalDuration;
      const start = Math.max(0, Math.min(dur, action.start));
      const end = Math.max(0, Math.min(dur, action.end));
      if (end - start < MIN_SPAN) return state;
      const plain: TimelineItem[] = [
        { kind: "blank" as const, start: 0, end: start },
        { kind: "clip" as const, start, end },
        { kind: "blank" as const, start: end, end: dur },
      ].filter((c) => c.end - c.start >= 0.02);
      // The window comes from the whole clip, so it can grow or move to another moment. Parts the
      // user removed between two kept pieces stay removed.
      const withCuts = state.timeline.cuts.reduce(subtractCutFromClips, plain);
      const next = withCuts.some((c) => c.kind === "clip") ? withCuts : plain;
      const same = (a: TimelineItem[], b: TimelineItem[]) =>
        a.length === b.length &&
        a.every((c, i) => c.kind === b[i].kind && c.start === b[i].start && c.end === b[i].end);
      if (same(next, state.clips)) return state;
      const history = action.record === false ? state.history : pushHistory(state);
      return withDerived(dur, next, next.findIndex((c) => c.kind === "clip"), history);
    }

    case "UNDO": {
      if (state.history.length === 0) return state;
      const prev = state.history[state.history.length - 1];
      return withDerived(
        state.totalDuration,
        prev.clips,
        prev.selectedIndex,
        state.history.slice(0, -1)
      );
    }

    case "SYNC_DURATION": {
      const nextDur = Math.max(0.1, action.totalDuration);
      if (Math.abs(nextDur - state.totalDuration) < 0.01) return state;
      const prevDur = state.totalDuration;
      const fit = (clips: TimelineItem[]): TimelineItem[] => {
        const synced = clips
          .map((c, i) => {
            const isLast = i === clips.length - 1;
            const clampedStart = Math.min(c.start, nextDur);
            // If the last segment touched the previous end, extend/clamp its end to the exact new end
            // without pulling its start backward into the previous segment.
            const nextEnd =
              isLast && Math.abs(c.end - prevDur) < 0.05 ? nextDur : Math.min(c.end, nextDur);
            return { ...c, start: clampedStart, end: nextEnd };
          })
          .filter((c) => c.end - c.start >= 0.02);
        return synced.some((c) => c.kind === "clip")
          ? synced
          : [{ kind: "clip" as const, start: 0, end: nextDur }];
      };
      const clampSel = (sel: number | null, clips: TimelineItem[]) =>
        sel !== null ? Math.min(sel, clips.length - 1) : null;
      const nextClips = fit(state.clips);
      // Undo steps must fit the new duration too
      const history = state.history.map((h) => {
        const clips = fit(h.clips);
        return { ...h, clips, selectedIndex: clampSel(h.selectedIndex, clips) };
      });
      return withDerived(nextDur, nextClips, clampSel(state.selectedIndex, nextClips), history);
    }

    case "RESET_CLIP": {
      const dur = Math.max(0.1, action.totalDuration);
      return withDerived(dur, [{ kind: "clip", start: 0, end: dur }], 0, []);
    }

    default:
      return state;
  }
}
