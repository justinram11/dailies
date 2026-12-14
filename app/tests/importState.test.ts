// The header's import indicator (app/src/status/importState.ts): `ingest-event`s → what the
// chip says. Runs under Node's own TypeScript support: `pnpm -C app test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { IngestEvent } from "../src/api.ts";
import {
  announcement,
  chipText,
  isDriveRoot,
  reduceImport,
  replayImport,
} from "../src/status/importState.ts";

const req: IngestEvent = { type: "requested", root: "F:\\", label: "Pocket4P", profile: "p" };
const start: IngestEvent = {
  type: "started",
  ingestId: 1,
  root: "F:\\",
  clipsTotal: 55,
  filesTotal: 200,
  bytesToCopy: 4e9,
};
const prog = (clipsDone: number, bytesDone: number, phase: "copying" | "verifying", ms = 10_000) =>
  ({
    type: "progress",
    ingestId: 1,
    filesDone: 0,
    filesTotal: 200,
    clipsDone,
    clipsTotal: 30,
    bytesDone,
    bytesToCopy: 4e9,
    current: "DJI_0037_D.MP4",
    phase,
    elapsedMs: ms,
  }) satisfies IngestEvent;
const finished: IngestEvent = {
  type: "finished",
  ingestId: 1,
  summary: {
    clipsNew: 30,
    clipsExisting: 23,
    filesCopied: 110,
    root: "F:\\",
    clipsDeletedSkipped: 2,
  },
};
const lost: IngestEvent = {
  type: "failed",
  ingestId: 1,
  error: "the source went away or can't be read: reading F:\\DCIM\\x.MP4: (os error 433)",
};

test("copying shows the clip being copied of the ones to copy, speed and time left", () => {
  const s = replayImport([req, start, prog(11, 1e9, "copying")]);
  assert.ok(s);
  assert.equal(s.source, "Pocket4P");
  assert.equal(chipText(s).long, "Copying 12 of 30 clips");
  assert.equal(s.speed, 1e8);
  assert.equal(s.etaS, 30);
  const v = reduceImport(s, prog(11, 1.2e9, "verifying"));
  assert.equal(chipText(v!).long, "Verifying 12 of 30 clips");
});

test("no speed or estimate in the first seconds", () => {
  const s = replayImport([req, start, prog(0, 1e8, "copying", 1500)]);
  assert.equal(s?.speed, null);
  assert.equal(s?.etaS, null);
});

test("done means safe to unplug a drive, with the counts", () => {
  const s = replayImport([req, start, prog(29, 4e9, "verifying"), finished]);
  assert.ok(s);
  assert.equal(s.phase, "done");
  assert.equal(chipText(s).long, "Done — safe to unplug");
  assert.deepEqual(
    [s.result?.imported, s.result?.alreadyHad, s.result?.deletedSkipped],
    [30, 23, 2],
  );
  assert.match(announcement(s), /Safe to unplug/);
  // Processing follows, then ready.
  const p = reduceImport(s, {
    type: "processing",
    ingestId: 1,
    clips: 30,
    jobsPending: 9,
    jobsFailed: 0,
  });
  assert.equal(p?.processing?.jobsPending, 9);
  const r = reduceImport(p, { type: "ready", ingestId: 1, clips: 30, days: [] });
  assert.equal(r?.processing?.ready, true);
  assert.equal(r?.phase, "done");
});

test("a folder import is done, not 'safe to unplug'", () => {
  const s = replayImport([
    { ...req, root: "D:\\Footage\\card", label: null },
    { ...start, root: "D:\\Footage\\card" },
    {
      ...finished,
      summary: { ...(finished as { summary: object }).summary, root: "D:\\Footage\\card" },
    } as IngestEvent,
  ]);
  assert.equal(s?.source, "card");
  assert.equal(chipText(s!).long, "Import done");
  assert.ok(isDriveRoot("F:\\") && isDriveRoot("/Volumes/Pocket4P") && !isDriveRoot("D:\\x"));
});

test("a USB drop shows disconnected, and the replug resumes", () => {
  const d = replayImport([req, start, prog(3, 5e8, "copying"), lost]);
  assert.equal(d?.phase, "disconnected");
  assert.equal(chipText(d!).long, "Disconnected — plug back in to resume");
  assert.match(announcement(d), /Plug it back in/);
  const back = reduceImport(d, req);
  assert.equal(back?.phase, "detected");
  assert.equal(back?.resumed, true);
  assert.equal(chipText(back!).long, "Resuming…");
  // Any other failure is "stopped".
  const f = replayImport([
    req,
    { type: "failed", ingestId: 0, error: "cannot import: no exiftool" },
  ]);
  assert.equal(f?.phase, "failed");
});

test("a new import replaces a finished one; stray processing events don't resurrect", () => {
  const s = replayImport([req, start, finished]);
  const next = reduceImport(s, { ...req, root: "G:\\", label: "OTHER" });
  assert.equal(next?.source, "OTHER");
  assert.equal(next?.resumed, false);
  assert.equal(reduceImport(null, { type: "ready", ingestId: 1, clips: 1, days: [] }), null);
});
