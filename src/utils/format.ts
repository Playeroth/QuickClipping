import type { CaptureStatus } from "../types/ipc";

export function formatTime(secs: number): string {
  if (!Number.isFinite(secs) || secs < 0) return "0:00.0";
  const totalTenths = Math.round(secs * 10);
  const mins = Math.floor(totalTenths / 600);
  const remTenths = totalTenths - mins * 600;
  const whole = Math.floor(remTenths / 10);
  const tenths = remTenths - whole * 10;
  return `${mins}:${whole.toString().padStart(2, "0")}.${tenths}`;
}

export function formatShortDuration(secs: number): string {
  if (!Number.isFinite(secs) || secs < 0) return "0:00";
  const mins = Math.floor(secs / 60);
  const whole = Math.floor(secs % 60);
  return `${mins}:${whole.toString().padStart(2, "0")}`;
}

export function formatReadableDuration(secs: number): string {
  if (!Number.isFinite(secs) || secs <= 0) return "0s";
  const rounded = Math.round(secs * 100) / 100;
  if (rounded < 60) {
    return `${Number(rounded.toFixed(2))}s`;
  }
  const mins = Math.floor(rounded / 60);
  const rem = Math.round((rounded - mins * 60) * 100) / 100;
  const whole = Math.floor(rem);
  const frac = Math.round((rem - whole) * 100);
  const wholeStr = whole.toString().padStart(2, "0");
  if (frac === 0) {
    return `${mins}:${wholeStr} minutes`;
  }
  return `${mins}:${wholeStr}.${frac.toString().padStart(2, "0")} minutes`;
}

export function formatDecimalMb(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0.0 MB";
  const mb = bytes / 1_000_000;
  return mb >= 100 ? `${mb.toFixed(0)} MB` : `${mb.toFixed(1)} MB`;
}

export function formatRelativeDate(ms: number): string {
  const date = new Date(ms);
  const now = Date.now();
  const diffSec = Math.max(0, Math.floor((now - ms) / 1000));
  if (diffSec < 60) return "Just now";
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m ago`;
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h ago`;
  return date.toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

/** True when two statuses render identically, so the 1 s poll can skip a re-render. */
export function isSameVisibleStatus(a: CaptureStatus | null, b: CaptureStatus): boolean {
  return (
    a !== null &&
    a.state === b.state &&
    a.lastError === b.lastError &&
    a.noVideoSignal === b.noVideoSignal &&
    a.waitingForGame === b.waitingForGame &&
    Math.round(a.bufferedSecs) === Math.round(b.bufferedSecs) &&
    a.bufferedMb.toFixed(0) === b.bufferedMb.toFixed(0) &&
    Math.floor(a.manualRecordingSecs) === Math.floor(b.manualRecordingSecs)
  );
}

/**
 * Matches a clip filename against a flexible "any contain" search query:
 * - Splits query by whitespace; all tokens must match.
 * - Matches raw lowercase, punctuation-stripped text, and digits-only sequences
 *   (so both "18 12" and "1812" match "Clip_d18-m12-y26_01-39-15.mp4").
 */
export function matchesClipQuery(fileName: string, query: string): boolean {
  const trimmed = query.trim().toLowerCase();
  if (!trimmed) return true;
  const lower = fileName.toLowerCase();
  const compact = lower.replace(/[^a-z0-9]/g, "");
  const digits = lower.replace(/[^0-9]/g, "");
  const tokens = trimmed.split(/\s+/).filter(Boolean);
  return tokens.every((tok) => {
    if (lower.includes(tok)) return true;
    const tokCompact = tok.replace(/[^a-z0-9]/g, "");
    if (!tokCompact) return false;
    if (compact.includes(tokCompact)) return true;
    if (/^\d+$/.test(tokCompact) && digits.includes(tokCompact)) return true;
    return false;
  });
}

/**
 * Safely evaluates a basic math expression (+, -, *, /, parentheses, decimals)
 * without using eval(). Returns null on invalid or non-finite input.
 */
export function evaluateMathExpression(raw: string): number | null {
  const expr = raw.replace(/\s+/g, "");
  if (!expr || !/^[0-9+\-*/().]+$/.test(expr)) return null;

  let pos = 0;
  let depth = 0;
  const MAX_DEPTH = 32;

  const parseExpression = (): number => {
    if (++depth > MAX_DEPTH) return NaN;
    let left = parseTerm();
    while (pos < expr.length && (expr[pos] === "+" || expr[pos] === "-")) {
      const op = expr[pos++];
      const right = parseTerm();
      left = op === "+" ? left + right : left - right;
    }
    depth--;
    return left;
  };

  const parseTerm = (): number => {
    let left = parseFactor();
    while (pos < expr.length && (expr[pos] === "*" || expr[pos] === "/")) {
      const op = expr[pos++];
      const right = parseFactor();
      if (op === "*") left *= right;
      else left = right === 0 ? NaN : left / right;
    }
    return left;
  };

  const parseFactor = (): number => {
    if (expr[pos] === "+") {
      pos++;
      return parseFactor();
    }
    if (expr[pos] === "-") {
      pos++;
      return -parseFactor();
    }
    if (expr[pos] === "(") {
      pos++;
      const val = parseExpression();
      if (expr[pos] !== ")") return NaN;
      pos++;
      return val;
    }
    const start = pos;
    let sawDot = false;
    while (pos < expr.length && ((expr[pos] >= "0" && expr[pos] <= "9") || expr[pos] === ".")) {
      if (expr[pos] === ".") {
        if (sawDot) return NaN;
        sawDot = true;
      }
      pos++;
    }
    if (pos === start) return NaN;
    return Number(expr.slice(start, pos));
  };

  const result = parseExpression();
  if (pos !== expr.length || !Number.isFinite(result)) return null;
  return result;
}

/** Windows paths can differ in case and slash direction and still be the same file. */
export const isSamePath = (a: string, b: string): boolean =>
  a.replace(/\//g, "\\").toLowerCase() === b.replace(/\//g, "\\").toLowerCase();
