// The import indicator in the browser preview: `ingest_recent` answers with a card import in
// one of its states, picked by `?import=`: `copying` (default), `verifying`, `done`,
// `processing`, `ready`, `disconnected`, `paused`, `failed`, `folder` (a folder import, so no
// "safe to unplug"), `off` (nothing). `?import=live` plays a whole import instead: copying,
// a 4 s USB drop and the automatic resume, verifying, done, processing, ready.
import type { IngestEvent } from "../api";
import { mockEmit } from "../settings/settingsMock";

type Ev<T extends IngestEvent["type"]> = Extract<IngestEvent, { type: T }>;

const GB = 1e9;
const ROOT = "F:\\";
const name = (n: number) =>
  `DJI_20261127${String(74136 + n * 7).padStart(6, "0")}_${String(n).padStart(4, "0")}_D.MP4`;

const requested: Ev<"requested"> = {
  type: "requested",
  root: ROOT,
  label: "Pocket4P",
  profile: "dji_pocket4p",
};
/** The card holds 55 clips, 25 already in the library: 30 to copy (`progress.clipsTotal`). */
const started: Ev<"started"> = {
  type: "started",
  ingestId: 7,
  root: ROOT,
  clipsTotal: 55,
  filesTotal: 220,
  bytesToCopy: 4.1 * GB,
};
const progress = (
  clipsDone: number,
  bytesDone: number,
  phase: "copying" | "verifying",
  elapsedMs: number,
  total = 4.1 * GB,
): IngestEvent => ({
  type: "progress",
  ingestId: 7,
  filesDone: 100 + clipsDone * 3,
  filesTotal: 220,
  clipsDone,
  clipsTotal: 30,
  bytesDone,
  bytesToCopy: total,
  current: name(26 + clipsDone),
  phase,
  elapsedMs,
});
const finished = (root = ROOT): IngestEvent => ({
  type: "finished",
  ingestId: 7,
  summary: {
    clipsNew: 30,
    clipsExisting: 23,
    filesCopied: 112,
    root,
    sourceName: "Pocket 4 Pro",
    clipsDeletedSkipped: 2,
    deletedSkippedIds: [3, 4],
    clipsUndeleted: 0,
  },
});
const processing: Ev<"processing"> = {
  type: "processing",
  ingestId: 7,
  clips: 30,
  jobsPending: 214,
  jobsFailed: 0,
};

let playing = false;

export function mockIngestRecent(): IngestEvent[] {
  const v = new URLSearchParams(window.location.search).get("import") ?? "copying";
  const head = [requested, started];
  switch (v) {
    case "off":
      return [];
    case "live":
      // Once per page load (React's development double mount asks twice).
      if (!playing) {
        playing = true;
        window.setTimeout(playLive, 600);
      }
      return [];
    case "verifying":
      return [...head, progress(11, 1.52 * GB, "verifying", 38_000)];
    case "done":
      return [...head, finished()];
    case "processing":
      return [...head, finished(), processing];
    case "ready":
      return [
        ...head,
        finished(),
        { type: "ready", ingestId: 7, clips: 30, days: ["2026-11-27"], failedJobs: 0 },
      ];
    case "disconnected":
      return [
        ...head,
        progress(0, 0.31 * GB, "copying", 7_000),
        {
          type: "failed",
          ingestId: 7,
          error: `the source went away or can't be read: reading ${ROOT}DCIM\\DJI_001\\${name(26)}: A device which does not exist was specified. (os error 433)`,
        },
      ];
    case "paused":
      return [
        ...head,
        {
          type: "pausedForSpace",
          ingestId: 7,
          message:
            "Not enough space: this import needs 4.10 GB (plus 1.00 GB headroom), 3.20 GB is free on the library drive. Nothing was copied; the card is untouched.",
        },
      ];
    case "failed":
      return [...head, { type: "failed", ingestId: 7, error: "cannot import: ExifTool not found" }];
    case "folder":
      return [
        { ...requested, root: "D:\\Footage\\Trip card backup", label: null },
        { ...started, root: "D:\\Footage\\Trip card backup" },
        finished("D:\\Footage\\Trip card backup"),
      ];
    default:
      return [...head, progress(11, 1.52 * GB, "copying", 38_000)];
  }
}

/** A whole import in about 40 s (a tick every 0.5 s), with the USB drop from the 28 Nov log. */
function playLive() {
  // `null`: a tick with nothing new (the card is unplugged for those 4 s).
  const steps: (IngestEvent | null)[] = [requested, started];
  const rate = 40e6;
  for (let i = 0; i < 4; i++)
    steps.push(progress(0, (i + 1) * 0.08 * GB, "copying", (i + 1) * 2000));
  steps.push({
    type: "failed",
    ingestId: 7,
    error: `the source went away or can't be read: reading ${ROOT}DCIM\\DJI_001\\${name(26)}: A device which does not exist was specified. (os error 433)`,
  });
  steps.push(null, null, null, null, null, null, null, requested, started);
  const per = (4.1 * GB) / 30;
  for (let c = 0; c < 30; c++) {
    const done = c * per + per * 0.8;
    steps.push(progress(c, done, "copying", (done / rate) * 1000));
    steps.push(progress(c, (c + 1) * per, "verifying", (((c + 1) * per) / rate) * 1000));
  }
  steps.push(
    finished(),
    processing,
    { ...processing, jobsPending: 120 },
    {
      ...processing,
      jobsPending: 31,
    },
  );
  steps.push({ type: "ready", ingestId: 7, clips: 30, days: ["2026-11-27"], failedJobs: 0 });
  let i = 0;
  const timer = window.setInterval(() => {
    if (i >= steps.length) return window.clearInterval(timer);
    const ev = steps[i++];
    if (ev) mockEmit("ingest-event", ev);
  }, 500);
}
