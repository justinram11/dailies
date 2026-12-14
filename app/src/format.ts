// Display helpers shared by the grid, timeline and detail panel.
import type { ColorProfile, LibraryClip } from "./api";

/** D19 display names. */
export const PROFILE_LABEL: Record<ColorProfile, string> = {
  dlog: "D-Log",
  dlog2: "D-Log2",
  hlg: "HLG",
  rec709: "Rec.709",
  unknown: "Unknown",
};

/** Log profiles: the viewer applies a LUT and `L` toggles it. */
export function isLog(p: ColorProfile): boolean {
  return p === "dlog" || p === "dlog2";
}

export function fmtDuration(s: number | null | undefined): string {
  if (s == null || !Number.isFinite(s)) return "–";
  const t = Math.max(0, Math.round(s));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const sec = t % 60;
  const mm = h ? String(m).padStart(2, "0") : String(m);
  return `${h ? `${h}:` : ""}${mm}:${String(sec).padStart(2, "0")}`;
}

/** Player time with tenths, e.g. 1:02.4 */
export function fmtTimecode(s: number): string {
  const t = Math.max(0, s);
  const m = Math.floor(t / 60);
  const sec = t - m * 60;
  return `${m}:${sec.toFixed(1).padStart(4, "0")}`;
}

/** Sizes in decimal units (what Explorer's "GB" drives and Google Drive quote), three
 * significant digits: 812 KB, 41.5 GB, 140 GB, 2.00 TB. */
export function fmtBytes(n: number): string {
  if (!Number.isFinite(n)) return "–";
  if (n < 1e3) return `${Math.max(0, Math.round(n))} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1e3;
  let u = 0;
  while (v >= 999.5 && u < units.length - 1) {
    v /= 1e3;
    u += 1;
  }
  const digits = u === 0 || v >= 99.95 ? 0 : v >= 9.995 ? 1 : 2;
  return `${v.toFixed(digits)} ${units[u]}`;
}

/** Whole numbers with thousands separators. */
export function fmtCount(n: number): string {
  return Math.round(n).toLocaleString();
}

/** "1 clip", "5 clips". */
export function plural(n: number, one: string, many = `${one}s`): string {
  return `${fmtCount(n)} ${n === 1 ? one : many}`;
}

/** Time left, rounded the way it is uncertain: "under a minute", "12 min", "1 h 50 min",
 * "2 days". Null = no estimate yet. */
export function fmtEta(s: number | null | undefined): string | null {
  if (s == null || !Number.isFinite(s)) return null;
  if (s < 60) return "under a minute";
  if (s < 3600) return `${Math.round(s / 60)} min`;
  if (s < 86_400) {
    const m = Math.round(s / 600) * 10;
    const h = Math.floor(m / 60);
    return m % 60 ? `${h} h ${m % 60} min` : `${h} h`;
  }
  const d = Math.round(s / 86_400);
  return `${d} ${d === 1 ? "day" : "days"}`;
}

/** Transfer speed, e.g. "6.20 MB/s". */
export function fmtSpeed(bps: number | null | undefined): string | null {
  return bps == null || !Number.isFinite(bps) || bps <= 0 ? null : `${fmtBytes(bps)}/s`;
}

/** "just now", "12 min ago", "9 h ago", "3 days ago"; "never" for null. */
export function fmtAgo(ms: number | null | undefined, now = Date.now()): string {
  if (ms == null) return "never";
  const s = (now - ms) / 1000;
  if (s < 90) return "just now";
  if (s < 5400) return `${Math.round(s / 60)} min ago`;
  if (s < 172_800) return `${Math.round(s / 3600)} h ago`;
  return `${Math.round(s / 86_400)} days ago`;
}

/** A moment in the computer's own zone, short: "Nov 25, 3:02 PM" (year only when it isn't
 * this one); "never" for null. */
export function fmtWhen(ms: number | null | undefined): string {
  if (ms == null) return "never";
  const d = new Date(ms);
  return d.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    year: d.getFullYear() === new Date().getFullYear() ? undefined : "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}

/** Wall-clock time of day in the clip's own display zone (P2-T5). */
export function fmtTimeOfDay(startUtc: number | null, tzOffsetMin: number | null): string {
  if (startUtc == null) return "–";
  const d = new Date(startUtc + (tzOffsetMin ?? 0) * 60_000);
  return `${String(d.getUTCHours()).padStart(2, "0")}:${String(d.getUTCMinutes()).padStart(2, "0")}`;
}

/** Seconds since local midnight of the clip's day, in its display zone. */
export function secondsOfDay(startUtc: number, tzOffsetMin: number | null): number {
  const local = startUtc + (tzOffsetMin ?? 0) * 60_000;
  return (((local % 86_400_000) + 86_400_000) % 86_400_000) / 1000;
}

export function fmtDate(date: string): string {
  const d = new Date(`${date}T12:00:00Z`);
  if (Number.isNaN(d.getTime())) return "Unknown date";
  return d.toLocaleDateString(undefined, {
    weekday: "long",
    day: "numeric",
    month: "long",
    year: "numeric",
    timeZone: "UTC",
  });
}

/** Compact date for lists, e.g. "Tue, Nov 24, 2026". */
export function fmtDateShort(date: string): string {
  const d = new Date(`${date}T12:00:00Z`);
  if (Number.isNaN(d.getTime())) return "Unknown date";
  return d.toLocaleDateString(undefined, {
    weekday: "short",
    day: "numeric",
    month: "short",
    year: "numeric",
    timeZone: "UTC",
  });
}

export function isPortrait(c: Pick<LibraryClip, "width" | "height">): boolean {
  return (c.height ?? 0) > (c.width ?? 0);
}

/** Time (s) to seek to so the browser shows proxy frame `index` (it shows PTS <= t, P0-T5). */
export function frameTime(index: number, fps: number): number {
  return (index + 0.5) / fps;
}
