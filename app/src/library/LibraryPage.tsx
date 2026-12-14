// Library view (P3-T4): filter bar + virtualized grid, and the clip multi-select (its action
// bar under the filters, the result toast at the bottom). The selection is by clip id and
// always pruned to the clips shown, so a filter change or a refetch never leaves hidden
// clips selected.
import { useCallback, useMemo, useState, type KeyboardEvent } from "react";
import type { LibraryClip } from "../api";
import { ClipActionBar } from "../clips/ClipActionBar";
import { useClipResult } from "../clips/clipResult";
import { ClipToast } from "../clips/ClipToast";
import { useSelection } from "../clips/useSelection";
import type { Mods } from "../selection";
import { FilterBar } from "./FilterBar";
import { applyFilters, EMPTY_FILTERS, peopleIn, type Filters } from "./filters";
import { groupByDay } from "./gridLayout";
import { LibraryGrid } from "./LibraryGrid";
import "../clips/Clips.css";
import "./LibraryPage.css";

interface Props {
  clips: LibraryClip[] | null;
  error: string | null;
  selectedId: number | null;
  onSelect: (clip: LibraryClip) => void;
  onOpen: (clip: LibraryClip, t?: number, list?: LibraryClip[]) => void;
  /** Refetch the library (after a batch action or an Undo). */
  onChanged: () => void;
  /** Go to Recently deleted. */
  onDeleted: () => void;
}

export function LibraryPage({
  clips,
  error,
  selectedId,
  onSelect,
  onOpen,
  onChanged,
  onDeleted,
}: Props) {
  const [filters, setFilters] = useState<Filters>(EMPTY_FILTERS);
  const all = useMemo(() => clips ?? [], [clips]);
  const shown = useMemo(() => applyFilters(all, filters), [all, filters]);
  const people = useMemo(() => peopleIn(all), [all]);
  const speechKnown = useMemo(() => all.some((c) => c.hasSpeech != null), [all]);
  // The grid's order (by day, as shown): what Shift ranges and Select all follow.
  const order = useMemo(() => groupByDay(shown).flatMap((g) => g.clips.map((c) => c.id)), [shown]);
  const pick = useSelection(order);
  const toast = useClipResult(onChanged);
  const [evicted, pinned] = useMemo(() => {
    const byId = new Map(shown.map((c) => [c.id, c]));
    return [
      pick.ids.filter((id) => byId.get(id)?.originalState === "evicted"),
      pick.ids.filter((id) => byId.get(id)?.pinned),
    ];
  }, [pick.ids, shown]);

  const { sel, toggle } = pick;
  const onPick = useCallback(
    (c: LibraryClip, mods: Mods) => {
      // Shift with no anchor yet: the range starts at the current tile.
      if (mods.shift && sel.anchor == null && selectedId != null && selectedId !== c.id) {
        if (!sel.ids.has(selectedId)) toggle(selectedId);
      }
      toggle(c.id, mods);
    },
    [sel, selectedId, toggle],
  );

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key === "Escape" && pick.count > 0 && !e.defaultPrevented) {
      pick.clear();
      e.preventDefault();
    }
  };

  return (
    <div className="library-page" onKeyDown={onKeyDown}>
      <FilterBar
        value={filters}
        onChange={setFilters}
        people={people}
        speechKnown={speechKnown}
        shown={shown.length}
        total={all.length}
      >
        <button className="button--quiet library-page__deleted" onClick={onDeleted}>
          Recently deleted
        </button>
      </FilterBar>
      {error && (
        <p className="alert library-page__error" role="alert">
          {error}
        </p>
      )}
      {clips == null ? (
        error ? null : (
          <div className="library-skeleton" role="status" aria-label="Loading the library">
            {Array.from({ length: 18 }, (_, i) => (
              <div key={i} className="library-skeleton__tile">
                <div className="library-skeleton__media skeleton" />
                <div className="library-skeleton__meta skeleton" />
              </div>
            ))}
          </div>
        )
      ) : all.length === 0 ? (
        <div className="empty-state">
          <p className="empty-state__title">No clips yet</p>
          <p className="empty-state__hint">
            Plug in the camera, or use Import folder on the Status page.
          </p>
        </div>
      ) : shown.length === 0 ? (
        <div className="empty-state">
          <p className="empty-state__title">No clips match these filters</p>
          <button onClick={() => setFilters(EMPTY_FILTERS)}>Clear filters</button>
        </div>
      ) : (
        <LibraryGrid
          clips={shown}
          selectedId={selectedId}
          onSelect={onSelect}
          onOpen={(c, t) => onOpen(c, t, shown)}
          picked={pick.sel.ids}
          onPick={onPick}
          onPickAll={pick.all}
        />
      )}
      {/* Floats over the bottom of the grid, so selecting never moves the tiles. */}
      <div className="clip-dock">
        <ClipToast result={toast.result} onUndo={toast.undo} onDismiss={toast.dismiss} />
        {pick.count > 0 && (
          <ClipActionBar
            ids={pick.ids}
            total={pick.total}
            evicted={evicted}
            pinned={pinned}
            onAll={pick.all}
            onNone={pick.clear}
            onChanged={onChanged}
            onResult={toast.show}
            hint="Shift-click: a range · Ctrl-click: one more · Space: select · Esc: clear"
          />
        )}
      </div>
    </div>
  );
}
