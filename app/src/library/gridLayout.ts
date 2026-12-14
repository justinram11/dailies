// Pure layout of the virtualized library grid (P3-T4): day groups → header rows and tile
// rows with absolute offsets, so only the rows in view are rendered.
import type { LibraryClip } from "../api";

export interface DayGroup {
  date: string;
  clips: LibraryClip[];
}

export type GridRow =
  | {
      kind: "header";
      key: string;
      date: string;
      count: number;
      durationS: number;
      top: number;
      height: number;
    }
  | {
      kind: "tiles";
      key: string;
      date: string;
      clips: LibraryClip[];
      first: number;
      top: number;
      height: number;
    };

export interface GridMetrics {
  /** Tile width: the minimum from the tokens, or the fitted width after `fitTiles`. */
  tileW: number;
  tileH: number;
  /** Height of the tile's text row under the 16:9 picture. */
  metaH: number;
  gap: number;
  headerH: number;
  padding: number;
}

export interface GridLayout {
  rows: GridRow[];
  cols: number;
  height: number;
  /** Flat clip order (keyboard navigation) and, per clip, its tile row index. */
  order: LibraryClip[];
  rowOf: number[];
}

/** Group clips (already newest first) by local date, keeping order. */
export function groupByDay(clips: LibraryClip[]): DayGroup[] {
  const out: DayGroup[] = [];
  const idx = new Map<string, DayGroup>();
  for (const c of clips) {
    const d = c.localDate ?? "unknown date";
    let g = idx.get(d);
    if (!g) {
      g = { date: d, clips: [] };
      idx.set(d, g);
      out.push(g);
    }
    g.clips.push(c);
  }
  return out;
}

/** Widen the tiles so every row fills the available width (no ragged right edge):
 * as many columns as fit at the minimum tile width, then the leftover is shared out. */
export function fitTiles(m: GridMetrics, width: number): GridMetrics {
  const inner = Math.max(m.tileW, width - 2 * m.padding);
  const cols = Math.max(1, Math.floor((inner + m.gap) / (m.tileW + m.gap)));
  const tileW = Math.floor((inner - (cols - 1) * m.gap) / cols);
  return { ...m, tileW, tileH: Math.round((tileW * 9) / 16) + m.metaH };
}

export function layoutGrid(groups: DayGroup[], width: number, m: GridMetrics): GridLayout {
  const inner = Math.max(m.tileW, width - 2 * m.padding);
  const cols = Math.max(1, Math.floor((inner + m.gap) / (m.tileW + m.gap)));
  const rows: GridRow[] = [];
  const order: LibraryClip[] = [];
  const rowOf: number[] = [];
  let top = m.padding;
  for (const g of groups) {
    rows.push({
      kind: "header",
      key: `h:${g.date}`,
      date: g.date,
      count: g.clips.length,
      durationS: g.clips.reduce((s, c) => s + (c.durationS ?? 0), 0),
      top,
      height: m.headerH,
    });
    top += m.headerH;
    for (let i = 0; i < g.clips.length; i += cols) {
      const slice = g.clips.slice(i, i + cols);
      const rowIndex = rows.length;
      rows.push({
        kind: "tiles",
        key: `t:${g.date}:${i}`,
        date: g.date,
        clips: slice,
        first: order.length,
        top,
        height: m.tileH,
      });
      for (const c of slice) {
        order.push(c);
        rowOf.push(rowIndex);
      }
      top += m.tileH + m.gap;
    }
  }
  return { rows, cols, height: top + m.padding, order, rowOf };
}

/** Index of the first row whose bottom is below `y` (binary search; rows are sorted). */
export function firstRowAt(rows: GridRow[], y: number): number {
  let lo = 0;
  let hi = rows.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    const r = rows[mid]!;
    if (r.top + r.height < y) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** Rows intersecting [top, bottom], with `overscan` extra rows on each side. */
export function visibleRows(rows: GridRow[], top: number, bottom: number, overscan = 2): GridRow[] {
  const start = Math.max(0, firstRowAt(rows, top) - overscan);
  const out: GridRow[] = [];
  for (let i = start; i < rows.length; i++) {
    const r = rows[i]!;
    if (r.top > bottom && out.length > 0) {
      for (let j = i; j < Math.min(rows.length, i + overscan); j++) out.push(rows[j]!);
      break;
    }
    out.push(r);
  }
  return out;
}

/** Keyboard move in the grid: returns the new flat index. Up/down keep the column within
 * the neighbouring tile row (clamped to its length). */
export function moveSelection(
  layout: GridLayout,
  index: number,
  key: "left" | "right" | "up" | "down" | "home" | "end" | "pageUp" | "pageDown",
  pageRows = 4,
): number {
  const n = layout.order.length;
  if (n === 0) return -1;
  const i = Math.max(0, Math.min(index, n - 1));
  if (key === "left") return Math.max(0, i - 1);
  if (key === "right") return Math.min(n - 1, i + 1);
  if (key === "home") return 0;
  if (key === "end") return n - 1;
  const rowIdx = layout.rowOf[i]!;
  const row = layout.rows[rowIdx] as Extract<GridRow, { kind: "tiles" }>;
  const col = i - row.first;
  const step = key === "up" || key === "pageUp" ? -1 : 1;
  let hops = key === "pageUp" || key === "pageDown" ? pageRows : 1;
  let r = rowIdx;
  let target = row;
  while (hops > 0) {
    let k = r + step;
    while (k >= 0 && k < layout.rows.length && layout.rows[k]!.kind !== "tiles") k += step;
    if (k < 0 || k >= layout.rows.length) break;
    r = k;
    target = layout.rows[k] as Extract<GridRow, { kind: "tiles" }>;
    hops--;
  }
  return target.first + Math.min(col, target.clips.length - 1);
}
