import { useEffect, useRef } from "react";

interface UseBackHotkeyOptions {
  hotkey: string | undefined;
  onTrigger: () => void;
  enabled?: boolean;
  allowEscape?: boolean;
}

/**
 * Shared Backwards-navigation hotkey hook (default `Escape` on keydown,
 * optional solo `Shift` tap on keyup, or any configured single key on keydown)
 * used by Editor and Settings.
 */
export function useBackHotkey({
  hotkey,
  onTrigger,
  enabled = true,
  allowEscape = false,
}: UseBackHotkeyOptions) {
  const onTriggerRef = useRef(onTrigger);
  onTriggerRef.current = onTrigger;

  useEffect(() => {
    if (!enabled) return;
    const normalizedBack = (hotkey || "").trim().toLowerCase();
    let shiftSoloCandidate = false;

    const isEditableTarget = (target: EventTarget | null): boolean => {
      const el = target as HTMLElement | null;
      if (!el) return false;
      const tag = el.tagName;
      return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || el.isContentEditable;
    };

    const clearShiftSolo = () => {
      shiftSoloCandidate = false;
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (isEditableTarget(e.target)) return;
      if (allowEscape && e.key === "Escape" && !e.repeat) {
        e.preventDefault();
        e.stopImmediatePropagation();
        onTriggerRef.current();
        return;
      }
      if (normalizedBack === "shift") {
        if (e.key === "Shift" && !e.repeat && !e.ctrlKey && !e.altKey && !e.metaKey) {
          shiftSoloCandidate = true;
          return;
        }
        shiftSoloCandidate = false;
        return;
      }
      if (
        normalizedBack &&
        e.key.toLowerCase() === normalizedBack &&
        !e.repeat &&
        !e.ctrlKey &&
        !e.altKey &&
        !e.metaKey
      ) {
        e.preventDefault();
        e.stopImmediatePropagation();
        onTriggerRef.current();
      }
    };

    const onKeyUp = (e: KeyboardEvent) => {
      if (isEditableTarget(e.target)) {
        shiftSoloCandidate = false;
        return;
      }
      if (normalizedBack === "shift" && e.key === "Shift" && shiftSoloCandidate) {
        shiftSoloCandidate = false;
        onTriggerRef.current();
      }
    };

    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("keyup", onKeyUp);
    window.addEventListener("mousedown", clearShiftSolo, true);
    window.addEventListener("pointerdown", clearShiftSolo, true);
    window.addEventListener("wheel", clearShiftSolo, true);
    window.addEventListener("blur", clearShiftSolo);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("keyup", onKeyUp);
      window.removeEventListener("mousedown", clearShiftSolo, true);
      window.removeEventListener("pointerdown", clearShiftSolo, true);
      window.removeEventListener("wheel", clearShiftSolo, true);
      window.removeEventListener("blur", clearShiftSolo);
    };
  }, [hotkey, enabled, allowEscape]);
}
