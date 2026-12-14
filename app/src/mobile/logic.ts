// Pure helpers of the phone screens (no React, no runtime imports), so `pnpm test` runs
// them under Node directly.
import type { DayView, LibraryClip, Look, LooksView } from "./api";

export type Route =
  | { name: "days" }
  | { name: "day"; date: string }
  | { name: "clip"; id: number; t: number | null }
  | { name: "search"; q: string }
  | { name: "exports" };

export function parseRoute(hash: string): Route {
  const h = hash.replace(/^#/, "") || "/";
  const [path = "/", query = ""] = h.split("?");
  const q = new URLSearchParams(query);
  const parts = path.split("/").filter(Boolean);
  if (parts[0] === "day" && parts[1] && /^\d{4}-\d{2}-\d{2}$/.test(parts[1])) {
    return { name: "day", date: parts[1] };
  }
  if (parts[0] === "clip" && parts[1] && /^\d+$/.test(parts[1])) {
    const t = Number(q.get("t"));
    return { name: "clip", id: Number(parts[1]), t: q.has("t") && Number.isFinite(t) ? t : null };
  }
  if (parts[0] === "search") return { name: "search", q: q.get("q") ?? "" };
  if (parts[0] === "exports") return { name: "exports" };
  return { name: "days" };
}

export function href(r: Route): string {
  switch (r.name) {
    case "days":
      return "#/";
    case "day":
      return `#/day/${r.date}`;
    case "clip":
      return `#/clip/${r.id}${r.t != null ? `?t=${r.t.toFixed(2)}` : ""}`;
    case "search":
      return `#/search${r.q ? `?q=${encodeURIComponent(r.q)}` : ""}`;
    case "exports":
      return "#/exports";
  }
}

const LOG = new Set(["dlog", "dlog2"]);

/** The looks a log clip can be shown in: its configured look, vivid where a vivid LUT is
 * set up, and flat (no LUT). Nothing for clips that need no LUT. */
export function lookChoices(clip: LibraryClip, looks: LooksView | null): Look[] {
  if (!LOG.has(clip.colorProfile)) return [];
  const r = looks?.resolved[clip.colorProfile] ?? {};
  const out: Look[] = [];
  if (r.standard) out.push("standard");
  if (r.vivid && r.vivid !== r.standard) out.push("vivid");
  out.push("off");
  return out;
}

/** The look the player starts in: the configured one, flat when the viewer is set to show
 * log footage flat. */
export function initialLook(clip: LibraryClip, looks: LooksView | null): Look {
  const choices = lookChoices(clip, looks);
  if (choices.length === 0 || (looks && !looks.viewerRec709)) return "off";
  const sel = looks?.selected[clip.colorProfile] ?? "standard";
  return choices.includes(sel) ? sel : (choices[0] ?? "off");
}

export const LOOK_LABEL: Record<Look, string> = { standard: "Look", vivid: "Vivid", off: "Flat" };

/** Sprite tile shown for time `t`: the last tile whose frame is at or before it. */
export function tileAt(clip: LibraryClip, t: number): number | undefined {
  const th = clip.thumbs;
  if (!th) return undefined;
  const fps = clip.proxyFps ?? th.fps ?? 30;
  let best = 0;
  th.frames.forEach((f, i) => {
    // The browser shows the frame whose PTS is at or before t (format.ts frameTime).
    if ((f + 0.5) / fps <= t + 1e-3) best = i;
  });
  return best;
}

export interface Group {
  key: string;
  title: string | null;
  clips: LibraryClip[];
}

/** A day's clips in runs under their event (clips outside any event form untitled runs). */
export function groupByEvent(day: DayView): Group[] {
  const groups: Group[] = [];
  for (const c of day.clips) {
    const t = c.startUtc ?? 0;
    const ev = day.events.find((e) => t >= e.tStartUtc && t <= e.tEndUtc) ?? null;
    const id = ev ? `e${ev.id}` : "none";
    const last = groups.at(-1);
    if (last && last.key.startsWith(`${id}-`)) last.clips.push(c);
    else groups.push({ key: `${id}-${groups.length}`, title: ev?.title ?? null, clips: [c] });
  }
  return groups;
}

export interface Range {
  t0: number | null;
  t1: number | null;
}
