/**
 * Central UI Style Recipes
 *
 * Change a recipe here to update every matching button, card, input, badge, or
 * slider across the entire app. Theme colors & radii live in `src/index.css` (@theme).
 */

export function cx(...parts: Array<string | false | null | undefined>): string {
  return parts.filter(Boolean).join(" ");
}

export const ui = {
  button: {
    primary:
      "rounded-control bg-accent text-zinc-100 transition hover:bg-accent-hover disabled:opacity-50",
    secondary:
      "rounded-control bg-zinc-800 text-zinc-200 transition hover:bg-zinc-700 hover:text-white disabled:opacity-50",
    subtle:
      "rounded-control bg-zinc-900 text-zinc-300 transition hover:bg-zinc-800 hover:text-white disabled:opacity-50",
    danger:
      "rounded-control bg-red-700 text-white transition hover:bg-red-600 disabled:opacity-50",
    dangerSoft:
      "rounded-control bg-red-950/80 text-red-200 transition hover:bg-red-900/90 disabled:opacity-50",
    success:
      "rounded-control bg-emerald-900/80 text-emerald-100 transition hover:bg-emerald-800/80 disabled:opacity-50",
    icon:
      "rounded-control bg-zinc-800 p-1.5 text-zinc-300 transition hover:bg-zinc-700 hover:text-white disabled:opacity-50",
    iconGhost:
      "rounded-control p-1 text-zinc-400 transition hover:bg-zinc-800 hover:text-white",
    iconDanger:
      "rounded-control bg-zinc-800 p-1.5 text-zinc-300 transition hover:bg-red-950 hover:text-red-400 disabled:opacity-50",
  },
  card: {
    section: "rounded-control border border-zinc-800 bg-zinc-950/70 p-3.5",
    sidebar: "rounded-control border border-zinc-800 bg-zinc-950/75 p-3",
    toolbar: "border-b border-zinc-800 bg-zinc-900/95 px-4 py-2.5",
    clip: "rounded-panel border border-zinc-800 bg-zinc-900/80 transition hover:border-zinc-600 hover:bg-zinc-900",
    pendingClip: "rounded-panel border border-zinc-700/80 bg-zinc-900/90",
  },
  input: {
    field:
      "rounded-control border border-zinc-700 bg-zinc-900 text-zinc-100 outline-none focus:border-accent-border disabled:opacity-40",
    search:
      "rounded-control border border-zinc-800 bg-zinc-900 text-zinc-100 placeholder-zinc-500 outline-none focus:border-accent-border",
    range: "accent-accent-bright",
    checkbox: "accent-accent-bright",
  },
  heading: {
    section: "text-[11px] font-semibold uppercase tracking-wider text-zinc-400",
  },
  kbd: "rounded-chip border border-zinc-700/70 bg-zinc-800 px-1.5 py-0.5 text-zinc-200",
  badge: {
    overlay: "pointer-events-none rounded-chip bg-black/80 px-1.5 py-0.5 font-medium",
  },
  modal: {
    backdrop: "fixed inset-0 z-50 flex items-center justify-center bg-black/75 p-4 backdrop-blur-sm",
    shell: "flex max-h-[88vh] w-full max-w-lg flex-col overflow-hidden rounded-panel border border-zinc-800 bg-zinc-900 shadow-2xl",
  },
  dropdown: {
    menu: "absolute right-0 top-full z-30 mt-1 max-h-44 w-full overflow-y-auto rounded-control border border-zinc-700 bg-zinc-900 py-1 shadow-xl",
    item: "flex w-full items-center px-2.5 py-1.5 text-left text-xs text-zinc-200 transition hover:bg-zinc-800 hover:text-white",
    itemSelected: "bg-accent/40 text-white",
  },
} as const;
