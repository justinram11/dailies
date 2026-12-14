// Clip multi-select (app/src/selection.ts): Library grid, search results, Recently deleted.
// Runs under Node's own TypeScript support: `pnpm -C app test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  click,
  clickIntent,
  clipOrder,
  confirmMatches,
  NONE,
  picked,
  prune,
  selectAll,
  type Selection,
} from "../src/selection.ts";

const ids = (s: Selection) => [...s.ids].sort((a, b) => a - b);
const shift = { shift: true };

test("keyed by clip id: toggle one, Ctrl-click another, toggle off again", () => {
  const order = [101, 205, 37, 4];
  let s = click(NONE, order, 205);
  s = click(s, order, 4);
  assert.deepEqual(ids(s), [4, 205]);
  s = click(s, order, 205);
  assert.deepEqual(ids(s), [4]);
  assert.equal(s.anchor, 205);
});

test("Shift selects the range from the anchor in the order shown, either direction", () => {
  const order = [9, 7, 5, 3, 1];
  let s = click(NONE, order, 7);
  s = click(s, order, 3, shift);
  assert.deepEqual(picked(s, order), [7, 5, 3]);
  // The anchor stays: another Shift-click extends from it the other way.
  s = click(s, order, 9, shift);
  assert.deepEqual(picked(s, order), [9, 7, 5, 3]);
  // No anchor yet: Shift-click selects just that one.
  assert.deepEqual(ids(click(NONE, order, 5, shift)), [5]);
});

test("a clip that isn't shown can't be selected", () => {
  assert.equal(click(NONE, [1, 2], 9), NONE);
});

test("select all / none", () => {
  const order = [3, 1, 2];
  const all = selectAll(order);
  assert.deepEqual(picked(all, order), [3, 1, 2]);
  assert.equal(all.anchor, 3);
  assert.deepEqual(picked(NONE, order), []);
  assert.deepEqual(selectAll([]).anchor, null);
});

test("after a refetch or a filter change, hidden clips drop out of the selection", () => {
  let s = NONE;
  for (const id of [10, 20, 30]) s = click(s, [10, 20, 30, 40], id);
  const filtered = [40, 20];
  const p = prune(s, filtered);
  assert.deepEqual(ids(p), [20]);
  assert.equal(p.anchor, null, "the anchor (30) is hidden");
  assert.equal(prune(p, filtered), p, "nothing to prune: same object");
  // Shown again later: it stays unselected (prune is not a filter view).
  assert.deepEqual(picked(p, [10, 20, 30, 40]), [20]);
});

test("actions apply to exactly the selected clips that are shown, in the order shown", () => {
  let s = NONE;
  for (const id of [5, 8, 13]) s = click(s, [5, 8, 13, 21], id);
  // The grid reloads in another order and 13 was deleted elsewhere.
  const now = [21, 8, 5];
  assert.deepEqual(picked(s, now), [8, 5]);
  assert.ok(!picked(s, now).includes(21));
  assert.ok(!picked(s, now).includes(13));
});

test("search: moments map to their clips, deduped, in order of first appearance", () => {
  const moments = [
    { clipId: 7, t0: 1 },
    { clipId: 3, t0: 0 },
    { clipId: 7, t0: 40 },
    { clipId: 9, t0: 2 },
    { clipId: 3, t0: 12 },
  ];
  assert.deepEqual(clipOrder(moments), [7, 3, 9]);
  assert.deepEqual(clipOrder([]), []);
});

test("search: selecting one moment selects its clip, so every moment of it shows selected", () => {
  const moments = [{ clipId: 7 }, { clipId: 3 }, { clipId: 7 }, { clipId: 9 }];
  const order = clipOrder(moments);
  const s = click(NONE, order, moments[2]!.clipId);
  assert.deepEqual(
    moments.map((m) => s.ids.has(m.clipId)),
    [true, false, true, false],
  );
  // Shift from clip 7 to the moment of clip 9 covers the clips in between (3), once each.
  const r = click(s, order, 9, shift);
  assert.deepEqual(picked(r, order), [7, 3, 9]);
  // A new query without clip 3: the action applies to 7 and 9 only.
  assert.deepEqual(picked(r, clipOrder([{ clipId: 9 }, { clipId: 7 }])), [9, 7]);
});

test("click intent: plain click opens until something is selected, then toggles", () => {
  assert.equal(clickIntent(false, {}), "open");
  assert.equal(clickIntent(true, {}), "toggle");
  assert.equal(clickIntent(false, { ctrlKey: true }), "toggle");
  assert.equal(clickIntent(false, { metaKey: true }), "toggle");
  assert.equal(clickIntent(false, { shiftKey: true }), "range");
  assert.equal(clickIntent(true, { shiftKey: true, ctrlKey: true }), "range");
});

test("confirm phrase: trimmed, case-insensitive, non-empty and equal", () => {
  assert.ok(confirmMatches("delete 3 clips", "delete 3 clips"));
  assert.ok(confirmMatches("  Delete 3 CLIPS ", "delete 3 clips"));
  assert.ok(!confirmMatches("delete 3 clip", "delete 3 clips"));
  assert.ok(!confirmMatches("delete 3 clips please", "delete 3 clips"));
  assert.ok(!confirmMatches("", "delete 3 clips"));
  assert.ok(!confirmMatches("", ""));
  assert.ok(!confirmMatches("   ", "  "));
  assert.ok(!confirmMatches("anything", null));
  assert.ok(!confirmMatches("anything", undefined));
});
