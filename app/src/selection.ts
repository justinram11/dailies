// Clip multi-select (Library grid, search results, Recently deleted): keyed by clip id,
// never by position, so the virtualized grid, a refetch or a filter change can't make an
// action hit other clips. The same rules as the face multi-select (people/selection.ts):
// Shift-click selects the range from the anchor, Ctrl/Cmd-click or the checkbox toggles one,
// and actions apply to exactly the selected clips that are shown. Pure functions (tested in
// app/tests/clipSelection.test.ts); no imports, so the tests run this file directly under
// Node. The React side is `useSelection` (clips/useSelection.ts).

export interface Selection {
  /** Selected ids (clip ids). */
  readonly ids: ReadonlySet<number>;
  /** Where a Shift range starts: the last item clicked without Shift. */
  readonly anchor: number | null;
}

export const NONE: Selection = { ids: new Set(), anchor: null };

export interface Mods {
  /** Shift: select the range from the anchor to here (added to the selection). */
  shift?: boolean;
}

/** The selection after toggling (or Shift: range-selecting to) `id`, with `order` the ids as
 * shown. An id that isn't shown changes nothing. */
export function click(
  sel: Selection,
  order: readonly number[],
  id: number,
  mods: Mods = {},
): Selection {
  const at = order.indexOf(id);
  if (at < 0) return sel;
  const from = sel.anchor == null ? -1 : order.indexOf(sel.anchor);
  if (mods.shift && from >= 0) {
    const ids = new Set(sel.ids);
    const [a, b] = from <= at ? [from, at] : [at, from];
    for (const x of order.slice(a, b + 1)) ids.add(x);
    return { ids, anchor: sel.anchor };
  }
  const ids = new Set(sel.ids);
  if (ids.has(id)) ids.delete(id);
  else ids.add(id);
  return { ids, anchor: id };
}

/** Every id shown. */
export function selectAll(order: readonly number[]): Selection {
  return { ids: new Set(order), anchor: order[0] ?? null };
}

/** Drop selected ids that are no longer shown (after a refetch or a filter change). Same
 * object when nothing changes, so it can run in a memo without looping. */
export function prune(sel: Selection, order: readonly number[]): Selection {
  const shown = new Set(order);
  const gone = [...sel.ids].some((x) => !shown.has(x));
  const anchorGone = sel.anchor != null && !shown.has(sel.anchor);
  if (!gone && !anchorGone) return sel;
  return {
    ids: new Set([...sel.ids].filter((x) => shown.has(x))),
    anchor: anchorGone ? null : sel.anchor,
  };
}

/** The ids an action applies to: exactly the selected ones that are shown, in the order
 * shown. */
export function picked(sel: Selection, order: readonly number[]): number[] {
  return order.filter((x) => sel.ids.has(x));
}

/** What a click on a tile or a result does. With nothing selected a plain click keeps its
 * old meaning (`"open"`: make it current / open it); once something is selected, a plain
 * click toggles too, so a selection can be built without holding a key. Shift selects a
 * range, Ctrl/Cmd toggles one. */
export function clickIntent(
  selecting: boolean,
  e: { shiftKey?: boolean; ctrlKey?: boolean; metaKey?: boolean },
): "open" | "toggle" | "range" {
  if (e.shiftKey) return "range";
  if (e.ctrlKey || e.metaKey) return "toggle";
  return selecting ? "toggle" : "open";
}

/** Search results are moments; the selection is by clip. The clips in order of their first
 * appearance among the moments (several moments of one clip count once): the order Shift
 * ranges follow. */
export function clipOrder(moments: readonly { clipId: number }[]): number[] {
  const seen = new Set<number>();
  const out: number[] = [];
  for (const m of moments) {
    if (seen.has(m.clipId)) continue;
    seen.add(m.clipId);
    out.push(m.clipId);
  }
  return out;
}

/** The typed confirmation for deleting footage that has no backup: the service's phrase,
 * compared trimmed and case-insensitively. Nothing matches an empty or missing phrase. */
export function confirmMatches(typed: string, phrase: string | null | undefined): boolean {
  const want = (phrase ?? "").trim().toLowerCase();
  if (!want) return false;
  return typed.trim().toLowerCase() === want;
}
