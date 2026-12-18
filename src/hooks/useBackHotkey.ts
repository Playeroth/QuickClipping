import { useEffect } from "react";

interface UseBackHotkeyOptions {
  hotkey: string | undefined;
  onTrigger: () => void;
  enabled?: boolean;
  allowEscape?: boolean;
}

/**
 * Shared Backwards-navigation hotkey hook (default `Shift`, solo tap on keyup,
 * or any configured single key on keydown) used by Editor and Settings.
 */
export function useBackHotkey({
  hotkey,
  onTrigger,
  enabled = true,
  allowEscape = false,
}: UseBackHotkeyOptions) {
  useEffect(() => {
    if (!enabled) return;
    const normalizedBack = (hotkey || "").trim().toLowerCase();
    let shiftSoloCandidate = false;

    const isEditableTarget = (target: EventTarget | null): boolean => {
      const tag = (target as HTMLElement | null)?.tagName;
      return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT";
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (isEditableTarget(e.target)) return;
      if (allowEscape && e.key === "Escape") {
        e.preventDefault();
        e.stopImmediatePropagation();
        onTrigger();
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
        !e.ctrlKey &&
        !e.altKey &&
        !e.metaKey
      ) {
        e.preventDefault();
        e.stopImmediatePropagation();
        onTrigger();
      }
    };

    const onKeyUp = (e: KeyboardEvent) => {
      if (isEditableTarget(e.target)) {
        shiftSoloCandidate = false;
        return;
      }
      if (normalizedBack === "shift" && e.key === "Shift" && shiftSoloCandidate) {
        shiftSoloCandidate = false;
        onTrigger();
      }
    };

    const onBlur = () => {
      shiftSoloCandidate = false;
    };

    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("keyup", onKeyUp);
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("keyup", onKeyUp);
      window.removeEventListener("blur", onBlur);
    };
  }, [hotkey, onTrigger, enabled, allowEscape]);
}
