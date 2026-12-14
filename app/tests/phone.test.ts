// Phone PWA helpers (app/src/mobile/logic.ts, P12-T5). Runs under Node's own TypeScript
// support: `pnpm -C app test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { DayView, LibraryClip, LooksView } from "../src/api.ts";
import {
  groupByEvent,
  href,
  initialLook,
  lookChoices,
  parseRoute,
  tileAt,
} from "../src/mobile/logic.ts";

function clip(over: Partial<LibraryClip>): LibraryClip {
  return {
    id: 1,
    originalName: "DJI_0001.MP4",
    startUtc: 0,
    tzOffsetMin: 0,
    localDate: "2026-11-24",
    timeFlag: null,
    durationS: 10,
    fps: 25,
    slowmoFactor: null,
    width: 3840,
    height: 2160,
    colorProfile: "dlog",
    colorProfileSource: "metadata",
    playable: "proxy",
    proxyW: 1920,
    proxyH: 1080,
    proxyFps: 25,
    proxyRev: "r",
    thumbs: null,
    backup: "off",
    originalState: "present",
    hasSpeech: null,
    people: [],
    pinned: false,
    ...over,
  };
}

const looks: LooksView = {
  luts: [],
  resolved: {
    dlog: { standard: "a.cube", vivid: "b.cube" },
    dlog2: { standard: "c.cube", vivid: null },
  },
  selected: { dlog: "vivid", dlog2: "standard" },
  viewerRec709: true,
};

test("routes round-trip and junk falls back to days", () => {
  for (const r of [
    { name: "days" },
    { name: "day", date: "2026-11-24" },
    { name: "clip", id: 42, t: 3.5 },
    { name: "clip", id: 7, t: null },
    { name: "search", q: "boats & gulls" },
    { name: "exports" },
  ] as const) {
    assert.deepEqual(parseRoute(href(r)), r);
  }
  assert.deepEqual(parseRoute(""), { name: "days" });
  assert.deepEqual(parseRoute("#/day/yesterday"), { name: "days" });
  assert.deepEqual(parseRoute("#/clip/abc"), { name: "days" });
  assert.deepEqual(parseRoute("#/clip/3?t=nope"), { name: "clip", id: 3, t: null });
});

test("look choices follow the profile and the configured LUTs", () => {
  assert.deepEqual(lookChoices(clip({}), looks), ["standard", "vivid", "off"]);
  assert.deepEqual(lookChoices(clip({ colorProfile: "dlog2" }), looks), ["standard", "off"]);
  assert.deepEqual(lookChoices(clip({ colorProfile: "hlg" }), looks), []);
  assert.deepEqual(lookChoices(clip({ colorProfile: "rec709" }), looks), []);
  assert.equal(initialLook(clip({}), looks), "vivid");
  assert.equal(initialLook(clip({ colorProfile: "dlog2" }), looks), "standard");
  assert.equal(initialLook(clip({ colorProfile: "hlg" }), looks), "off");
  // The viewer set to show log flat.
  assert.equal(initialLook(clip({}), { ...looks, viewerRec709: false }), "off");
});

test("scrub preview tile is the last one at or before the time", () => {
  const c = clip({
    thumbs: {
      tileW: 320,
      tileH: 180,
      cols: 4,
      count: 4,
      posterIndex: 1,
      fps: 25,
      frames: [0, 50, 100, 150],
      look: "standard",
      rev: "r",
    },
  });
  assert.equal(tileAt(c, 0), 0);
  assert.equal(tileAt(c, 1.99), 0);
  assert.equal(tileAt(c, 2.02), 1);
  assert.equal(tileAt(c, 9), 3);
  assert.equal(tileAt(clip({}), 3), undefined);
});

test("clips group into runs under their events", () => {
  const day: DayView = {
    date: "2026-11-24",
    summary: null,
    clips: [10, 20, 30, 40, 50].map((t, i) => clip({ id: i + 1, startUtc: t })),
    events: [
      { id: 1, title: "Walk", summary: null, tStartUtc: 15, tEndUtc: 35 },
      { id: 2, title: "Pub", summary: null, tStartUtc: 45, tEndUtc: 60 },
    ],
    highlights: [],
    lines: [],
    segments: [],
  };
  const g = groupByEvent(day);
  assert.deepEqual(
    g.map((x) => [x.title, x.clips.map((c) => c.id)]),
    [
      [null, [1]],
      ["Walk", [2, 3]],
      [null, [4]],
      ["Pub", [5]],
    ],
  );
});
