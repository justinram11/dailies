// Face multi-select for the People screens (a group's faces, a person's faces): keyed by
// face track id, never by position, so a refetch that reorders, adds or removes faces can't
// make an action hit other faces. Pure functions (tested in app/tests/selection.test.ts) plus
// a small hook. No imports: the tests run this file directly under Node.

export interface Selection {
  /** Selected face track ids. */
  readonly ids: ReadonlySet<number>;
  /** Where a Shift-click range starts: the last face clicked without Shift. */
  readonly anchor: number | null;
}

export const NONE: Selection = { ids: new Set(), anchor: null };

export interface Mods {
  /** Shift: select the range from the anchor to here (added to the selection). */
  shift?: boolean;
  /** Ctrl / Cmd, or the face's own checkbox: toggle this one face. */
  toggle?: boolean;
}

/** The selection after clicking face `id`, with `order` the faces as shown. */
export function clickFace(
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

/** Every face shown. */
export function selectAll(order: readonly number[]): Selection {
  return { ids: new Set(order), anchor: order[0] ?? null };
}

/** Drop selected faces that are no longer shown (after a refetch). Same object when nothing
 * changes, so it can run in an effect without looping. */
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

/** The track ids an action applies to: exactly the selected faces that are shown, in the
 * order shown. */
export function picked(sel: Selection, order: readonly number[]): number[] {
  return order.filter((x) => sel.ids.has(x));
}

/** The action payload for "Remove selected from group" (`null` when it isn't allowed: nothing
 * selected, or every face, which would empty the group). */
export function splitAction(
  clusterId: number,
  sel: Selection,
  order: readonly number[],
): { kind: "split_face_cluster"; cluster_id: number; track_ids: number[] } | null {
  const ids = picked(sel, order);
  if (ids.length === 0 || ids.length >= order.length) return null;
  return { kind: "split_face_cluster", cluster_id: clusterId, track_ids: ids };
}

/** "Selected are not a person". */
export function ignoreAction(
  sel: Selection,
  order: readonly number[],
): { kind: "ignore_faces"; track_ids: number[]; ignored: true } | null {
  const ids = picked(sel, order);
  return ids.length ? { kind: "ignore_faces", track_ids: ids, ignored: true } : null;
}

/** "Yes, it's them" / "Not them" on a person's faces. */
export function personFacesAction(
  kind: "confirm_face" | "reject_face",
  personId: number,
  sel: Selection,
  order: readonly number[],
): { kind: "confirm_face" | "reject_face"; track_ids: number[]; person_id: number } | null {
  const ids = picked(sel, order);
  return ids.length ? { kind, track_ids: ids, person_id: personId } : null;
}
