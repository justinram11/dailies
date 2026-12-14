// Pure layout of a day timeline (P3-T5): clips at their real time of day, overlapping
// clips stacked in lanes, gaps found, events as bands.
import type { EventRow, LibraryClip } from "../api";
import { secondsOfDay } from "../format";

export interface PlacedClip {
  clip: LibraryClip;
  /** Seconds since local midnight (may exceed 86400 for a clip that runs past midnight). */
  start: number;
  end: number;
  lane: number;
}

export interface Gap {
  start: number;
  end: number;
}

export interface Band {
  event: EventRow;
  start: number;
  end: number;
}

export interface DayLayout {
  clips: PlacedClip[];
  lanes: number;
  /** Visible range, whole hours around the clips (at least one hour). */
  from: number;
  to: number;
  gaps: Gap[];
  bands: Band[];
}

/** Gaps shorter than this are not marked. */
export const MIN_GAP_S = 15 * 60;

export function layoutDay(clips: LibraryClip[], events: EventRow[] = []): DayLayout {
  const timed = clips
    .filter((c) => c.startUtc != null)
    .map((c) => {
      const start = secondsOfDay(c.startUtc!, c.tzOffsetMin);
      const dur = Math.max(1, c.durationS ?? 1);
      return { clip: c, start, end: start + dur, lane: 0 };
    })
    .sort((a, b) => a.start - b.start || a.end - b.end);
  // Greedy interval partitioning: first lane that is free at the clip's start.
  const laneEnds: number[] = [];
  for (const p of timed) {
    let lane = laneEnds.findIndex((e) => e <= p.start);
    if (lane < 0) {
      lane = laneEnds.length;
      laneEnds.push(p.end);
    } else {
      laneEnds[lane] = p.end;
    }
    p.lane = lane;
  }
  // Gaps between the union of clip intervals.
  const gaps: Gap[] = [];
  let coveredTo = timed.length ? timed[0]!.start : 0;
  for (const p of timed) {
    if (p.start - coveredTo >= MIN_GAP_S) gaps.push({ start: coveredTo, end: p.start });
    coveredTo = Math.max(coveredTo, p.end);
  }
  const first = timed[0]?.start ?? 8 * 3600;
  const last = timed.reduce((m, p) => Math.max(m, p.end), first);
  let from = Math.floor(first / 3600) * 3600;
  let to = Math.ceil(last / 3600) * 3600;
  if (to - from < 3600) to = from + 3600;
  // Events use the zone of the day's first clip.
  const tz = clips.find((c) => c.tzOffsetMin != null)?.tzOffsetMin ?? 0;
  const bands = events.map((e) => ({
    event: e,
    start: secondsOfDay(e.tStartUtc, tz),
    end: secondsOfDay(e.tStartUtc, tz) + Math.max(1, (e.tEndUtc - e.tStartUtc) / 1000),
  }));
  for (const b of bands) {
    from = Math.min(from, Math.floor(b.start / 3600) * 3600);
    to = Math.max(to, Math.ceil(b.end / 3600) * 3600);
  }
  return { clips: timed, lanes: Math.max(1, laneEnds.length), from, to, gaps, bands };
}

/** Hour ticks for the axis. */
export function hourTicks(from: number, to: number): number[] {
  const out: number[] = [];
  for (let t = from; t <= to; t += 3600) out.push(t);
  return out;
}
