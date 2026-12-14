// Face multi-select → People action mapping (app/src/people/selection.ts). Runs under Node's
// own TypeScript support: `pnpm -C app test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  clickFace,
  ignoreAction,
  NONE,
  personFacesAction,
  picked,
  prune,
  selectAll,
  splitAction,
  type Selection,
} from "../src/people/selection.ts";

const ids = (s: Selection) => [...s.ids].sort((a, b) => a - b);
const plain = { toggle: true };
const shift = { shift: true, toggle: true };

test("click toggles one face; Ctrl-click adds another", () => {
  const order = [10, 20, 30, 40];
  let s = clickFace(NONE, order, 20, plain);
  assert.deepEqual(ids(s), [20]);
  s = clickFace(s, order, 40, plain);
  assert.deepEqual(ids(s), [20, 40]);
  s = clickFace(s, order, 20, plain);
  assert.deepEqual(ids(s), [40]);
  assert.equal(s.anchor, 20);
});

test("Shift-click selects the range from the anchor, either direction, adding to it", () => {
  const order = [1, 2, 3, 4, 5, 6];
  let s = clickFace(NONE, order, 2, plain);
  s = clickFace(s, order, 4, shift);
  assert.deepEqual(ids(s), [2, 3, 4]);
  s = clickFace(s, order, 6, plain);
  s = clickFace(s, order, 5, shift);
  assert.deepEqual(ids(s), [2, 3, 4, 5, 6]);
  // No anchor yet: Shift-click selects just that face.
  assert.deepEqual(ids(clickFace(NONE, order, 3, shift)), [3]);
});

test("a face not shown can't be selected", () => {
  assert.equal(clickFace(NONE, [1, 2], 9, plain), NONE);
});

// The reported bug: three scooter fronts selected, the group reloads in another order, and
// "Remove selected from group" must still move exactly those three, never the user's face.
test("actions use the selected track ids, whatever the order after a refetch", () => {
  const before = [3, 6, 8, 31];
  let s = NONE;
  for (const t of [3, 6, 8]) s = clickFace(s, before, t, plain);
  const after = [31, 8, 3, 6];
  assert.deepEqual(splitAction(7, s, after), {
    kind: "split_face_cluster",
    cluster_id: 7,
    track_ids: [8, 3, 6],
  });
  assert.deepEqual(ignoreAction(s, after), {
    kind: "ignore_faces",
    track_ids: [8, 3, 6],
    ignored: true,
  });
  assert.ok(!splitAction(7, s, after)!.track_ids.includes(31));
});

test("faces gone after a refetch drop out of the selection and the action", () => {
  let s = NONE;
  for (const t of [3, 6, 8]) s = clickFace(s, [3, 6, 8, 31], t, plain);
  const now = [31, 6];
  const p = prune(s, now);
  assert.deepEqual(ids(p), [6]);
  assert.equal(p.anchor, null, "the anchor (8) is gone");
  assert.deepEqual(picked(s, now), [6]);
  assert.equal(prune(p, now), p, "nothing to prune: same object");
});

test("remove from group needs some but not all faces", () => {
  const order = [1, 2, 3];
  assert.equal(splitAction(1, NONE, order), null);
  assert.equal(splitAction(1, selectAll(order), order), null);
  assert.equal(ignoreAction(NONE, order), null);
  assert.deepEqual(ignoreAction(selectAll(order), order)?.track_ids, [1, 2, 3]);
});

test("person page: confirm / reject exactly the selected faces", () => {
  const order = [5, 9, 12, 14];
  let s = clickFace(NONE, order, 9, plain);
  s = clickFace(s, order, 14, shift);
  assert.deepEqual(personFacesAction("confirm_face", 2, s, order), {
    kind: "confirm_face",
    track_ids: [9, 12, 14],
    person_id: 2,
  });
  assert.deepEqual(personFacesAction("reject_face", 2, s, [14, 5])?.track_ids, [14]);
  assert.equal(personFacesAction("reject_face", 2, NONE, order), null);
});
