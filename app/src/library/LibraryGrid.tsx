// Virtualized library grid (P3-T4): day headers + tile rows, only the rows in view are in
// the DOM. Keyboard: arrows move, Home/End, PageUp/PageDown, Enter opens the clip. Multi-
// select (by clip id, so it survives virtualization): Space toggles the current tile,
// Shift+Space selects the range to it, Ctrl/Cmd+A selects every clip shown.
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { LibraryClip } from "../api";
import { fmtDate, fmtDuration } from "../format";
import type { Mods } from "../selection";
import { useMedia } from "../media";
import { ClipTile } from "./ClipTile";
import {
  fitTiles,
  groupByDay,
  layoutGrid,
  moveSelection,
  visibleRows,
  type GridMetrics,
} from "./gridLayout";
import "./LibraryGrid.css";

interface Props {
  clips: LibraryClip[];
  selectedId: number | null;
  onSelect: (clip: LibraryClip) => void;
  onOpen: (clip: LibraryClip, t?: number) => void;
  /** Multi-select (optional: the self-test grid has none). */
  picked?: ReadonlySet<number>;
  onPick?: (clip: LibraryClip, mods: Mods) => void;
  onPickAll?: () => void;
  /** Exposed for the self-test: the scroll element. */
  scrollRef?: React.RefObject<HTMLDivElement | null>;
}

/** Grid geometry from the design tokens (so a visual pass changes one place). */
function readMetrics(el: HTMLElement): GridMetrics {
  const s = getComputedStyle(el);
  const px = (name: string, d: number) => parseFloat(s.getPropertyValue(name)) || d;
  const tileW = px("--grid-tile-width", 232);
  const metaH = px("--grid-tile-meta-height", 28);
  return {
    tileW,
    tileH: Math.round((tileW * 9) / 16) + metaH,
    metaH,
    gap: px("--grid-gap", 10),
    headerH: px("--grid-day-header-height", 40),
    padding: px("--space-5", 16),
  };
}

const KEYS: Record<string, Parameters<typeof moveSelection>[2]> = {
  ArrowLeft: "left",
  ArrowRight: "right",
  ArrowUp: "up",
  ArrowDown: "down",
  Home: "home",
  End: "end",
  PageUp: "pageUp",
  PageDown: "pageDown",
};

const NO_PICKS: ReadonlySet<number> = new Set();
const noPick = () => {};

export function LibraryGrid({
  clips,
  selectedId,
  onSelect,
  onOpen,
  picked = NO_PICKS,
  onPick = noPick,
  onPickAll,
  scrollRef,
}: Props) {
  const ownRef = useRef<HTMLDivElement>(null);
  const ref = scrollRef ?? ownRef;
  const { spriteFor } = useMedia();
  const [size, setSize] = useState({ w: 0, h: 0 });
  const [scrollTop, setScrollTop] = useState(0);
  const [base, setBase] = useState<GridMetrics | null>(null);
  // The token gives the minimum tile width; tiles stretch to fill the row.
  const metrics = useMemo(() => (base ? fitTiles(base, size.w) : null), [base, size.w]);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    setBase(readMetrics(el));
    const ro = new ResizeObserver(() => setSize({ w: el.clientWidth, h: el.clientHeight }));
    ro.observe(el);
    setSize({ w: el.clientWidth, h: el.clientHeight });
    return () => ro.disconnect();
  }, [ref]);

  const groups = useMemo(() => groupByDay(clips), [clips]);
  const layout = useMemo(
    () => (metrics ? layoutGrid(groups, size.w, metrics) : null),
    [groups, size.w, metrics],
  );
  const rows = useMemo(
    () => (layout ? visibleRows(layout.rows, scrollTop, scrollTop + size.h) : []),
    [layout, scrollTop, size.h],
  );
  const selectedIndex = useMemo(
    () => (layout && selectedId != null ? layout.order.findIndex((c) => c.id === selectedId) : -1),
    [layout, selectedId],
  );

  const onScroll = () => {
    const el = ref.current;
    if (el) setScrollTop(el.scrollTop);
  };

  // Keep the selected tile in view.
  useEffect(() => {
    const el = ref.current;
    if (!el || !layout || selectedIndex < 0) return;
    const row = layout.rows[layout.rowOf[selectedIndex]!]!;
    const header = metrics?.headerH ?? 0;
    if (row.top - header < el.scrollTop) el.scrollTop = Math.max(0, row.top - header);
    else if (row.top + row.height > el.scrollTop + el.clientHeight) {
      el.scrollTop = row.top + row.height - el.clientHeight + (metrics?.gap ?? 0);
    }
  }, [selectedIndex, layout, metrics, ref]);

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (!layout || layout.order.length === 0) return;
    if ((e.key === "a" || e.key === "A") && (e.ctrlKey || e.metaKey) && !e.altKey && onPickAll) {
      onPickAll();
      e.preventDefault();
      return;
    }
    if (e.key === " " && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const c = layout.order[selectedIndex < 0 ? 0 : selectedIndex];
      if (c) {
        if (selectedIndex < 0) onSelect(c);
        onPick(c, { shift: e.shiftKey });
      }
      e.preventDefault();
      return;
    }
    if (e.key === "Enter" && selectedIndex >= 0) {
      onOpen(layout.order[selectedIndex]!);
      e.preventDefault();
      return;
    }
    const k = KEYS[e.key];
    if (!k) return;
    const pageRows = Math.max(1, Math.floor(size.h / (metrics?.tileH ?? 160)));
    const next = moveSelection(layout, selectedIndex < 0 ? 0 : selectedIndex, k, pageRows);
    const c = layout.order[next];
    if (c) onSelect(c);
    e.preventDefault();
  };

  return (
    <div
      ref={ref}
      className={`library-grid${picked.size > 0 ? " library-grid--selecting" : ""}`}
      tabIndex={0}
      role="listbox"
      aria-label="Clips"
      aria-multiselectable="true"
      aria-activedescendant={selectedId != null ? `clip-${selectedId}` : undefined}
      onScroll={onScroll}
      onKeyDown={onKeyDown}
    >
      <div
        className="library-grid__canvas"
        style={
          {
            height: layout?.height ?? 0,
            "--tile-w": `${metrics?.tileW ?? 0}px`,
          } as React.CSSProperties
        }
      >
        {rows.map((r) =>
          r.kind === "header" ? (
            <div key={r.key} className="library-grid__day" style={{ top: r.top, height: r.height }}>
              <span className="library-grid__day-title">{fmtDate(r.date)}</span>
              <span className="library-grid__day-count">
                {r.count} clip{r.count === 1 ? "" : "s"} · {fmtDuration(r.durationS)}
              </span>
            </div>
          ) : (
            <div key={r.key} className="library-grid__row" style={{ top: r.top, height: r.height }}>
              {r.clips.map((c) => (
                <ClipTile
                  key={c.id}
                  clip={c}
                  spriteUrl={spriteFor(c)}
                  selected={c.id === selectedId}
                  picked={picked.has(c.id)}
                  selecting={picked.size > 0}
                  onSelect={onSelect}
                  onOpen={onOpen}
                  onPick={onPick}
                />
              ))}
            </div>
          ),
        )}
      </div>
    </div>
  );
}
