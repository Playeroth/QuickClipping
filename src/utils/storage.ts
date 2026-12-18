/**
 * Safe typed localStorage helpers so components don't repeat try/catch boilerplate.
 */

export function readStoredNumber(
  key: string,
  fallback: number,
  min: number,
  max: number
): number {
  try {
    const raw = window.localStorage.getItem(key);
    if (raw === null || raw.trim() === "") return fallback;
    const n = Number(raw);
    if (Number.isFinite(n)) {
      return Math.max(min, Math.min(max, n));
    }
  } catch {
    // ignore storage errors
  }
  return fallback;
}

export function readStoredBoolean(key: string, fallback: boolean): boolean {
  try {
    const raw = window.localStorage.getItem(key);
    if (raw === "true") return true;
    if (raw === "false") return false;
  } catch {
    // ignore storage errors
  }
  return fallback;
}

export function writeStoredValue(key: string, value: string | number | boolean): void {
  try {
    window.localStorage.setItem(key, String(value));
  } catch {
    // ignore storage errors
  }
}
