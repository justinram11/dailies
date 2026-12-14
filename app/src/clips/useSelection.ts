import { useCallback, useMemo, useState } from "react";
import { click, NONE, picked, prune, selectAll, type Mods, type Selection } from "../selection";

/** A clip multi-select over the ids shown in `order` (memoised by the caller). The selection
 * is always pruned to what is shown, so after a refetch or a filter change nothing stale is
 * acted on; `ids` is exactly what an action applies to. */
export function useSelection(order: readonly number[]) {
  const [raw, setRaw] = useState<Selection>(NONE);
  const sel = useMemo(() => prune(raw, order), [raw, order]);
  const ids = useMemo(() => picked(sel, order), [sel, order]);
  const toggle = useCallback(
    (id: number, mods: Mods = {}) => setRaw((s) => click(prune(s, order), order, id, mods)),
    [order],
  );
  const all = useCallback(() => setRaw(selectAll(order)), [order]);
  const clear = useCallback(() => setRaw(NONE), []);
  const has = useCallback((id: number) => sel.ids.has(id), [sel]);
  return { sel, ids, has, toggle, all, clear, count: ids.length, total: order.length };
}

export type ClipSelection = ReturnType<typeof useSelection>;
