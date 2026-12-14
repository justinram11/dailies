import { useCallback, useMemo, useState } from "react";
import { clickFace, NONE, picked, prune, selectAll, type Mods, type Selection } from "./selection";

/** A multi-select over faces shown in `order` (track ids, memoised by the caller). The
 * selection is always pruned to the faces shown, so after a refetch nothing stale is acted
 * on. */
export function useFaceSelection(order: readonly number[]) {
  const [raw, setRaw] = useState<Selection>(NONE);
  const sel = useMemo(() => prune(raw, order), [raw, order]);
  const ids = useMemo(() => picked(sel, order), [sel, order]);
  const click = useCallback(
    (id: number, mods: Mods) => setRaw((s) => clickFace(prune(s, order), order, id, mods)),
    [order],
  );
  const all = useCallback(() => setRaw(selectAll(order)), [order]);
  const clear = useCallback(() => setRaw(NONE), []);
  return { sel, ids, has: (id: number) => sel.ids.has(id), click, all, clear };
}
