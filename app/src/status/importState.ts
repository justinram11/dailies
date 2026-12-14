// The header's import indicator (ImportIndicator.tsx) as a pure reducer over `ingest-event`s,
// so it can replay `ingest_recent` on load and be tested under Node (tests/importState.test.ts).
import type { IngestEvent } from "../api";

export type ImportPhase =
  "detected" | "scanning" | "copying" | "verifying" | "done" | "disconnected" | "paused" | "failed";

export interface ImportCounts {
  clipsDone: number;
  clipsTotal: number;
  filesDone: number;
  filesTotal: number;
  bytesDone: number;
  bytesToCopy: number;
}

export interface ImportState {
  phase: ImportPhase;
  /** What the user calls it: the volume label ("Pocket4P") or the folder name. */
  source: string;
  root: string;
  /** A drive (F:\, /Volumes/X): "safe to unplug" applies. A folder import just says done. */
  removable: boolean;
  /** This run picked up after a disconnect (same root). */
  resumed: boolean;
  counts: ImportCounts;
  /** The file being copied or verified. */
  current: string | null;
  /** Bytes per second over the copy so far; null until there is enough to tell. */
  speed: number | null;
  /** Seconds left at that speed. */
  etaS: number | null;
  /** `done`: what the import did. */
  result: {
    imported: number;
    alreadyHad: number;
    deletedSkipped: number;
    broughtBack: number;
    filesCopied: number;
    deletedSkippedIds: number[];
  } | null;
  /** After `done`: the new clips' processing. */
  processing: { clips: number; jobsPending: number; jobsFailed: number; ready: boolean } | null;
  /** `paused` / `failed`: the service's words. */
  message: string | null;
}

const ZERO: ImportCounts = {
  clipsDone: 0,
  clipsTotal: 0,
  filesDone: 0,
  filesTotal: 0,
  bytesDone: 0,
  bytesToCopy: 0,
};

/** `F:\`, `F:`, `/Volumes/Pocket4P`, `/media/me/CARD`. */
export function isDriveRoot(root: string): boolean {
  return (
    /^[A-Za-z]:[\\/]?$/.test(root) ||
    /^\/(Volumes|media\/[^/]+|run\/media\/[^/]+)\/[^/]+\/?$/.test(root)
  );
}

function baseName(root: string): string {
  const parts = root.split(/[\\/]+/).filter(Boolean);
  return parts[parts.length - 1] ?? root;
}

/** The import stopped because the card or camera went away (the service's words). */
export function isDisconnect(error: string): boolean {
  return /went away|can't be read|device which does not exist|disconnected/i.test(error);
}

function fresh(root: string, label: string | null, prev: ImportState | null): ImportState {
  const resumed = prev != null && prev.phase === "disconnected" && prev.root === root;
  return {
    phase: "detected",
    source: label?.trim() || prev?.source || baseName(root),
    root,
    removable: isDriveRoot(root),
    resumed,
    counts: resumed && prev ? prev.counts : ZERO,
    current: null,
    speed: null,
    etaS: null,
    result: null,
    processing: null,
    message: null,
  };
}

/** Apply one event. `null` = nothing to show. Events of an earlier import's processing
 * only update `processing` when they are about the import shown. */
export function reduceImport(s: ImportState | null, ev: IngestEvent): ImportState | null {
  switch (ev.type) {
    case "requested":
      return fresh(ev.root, ev.label, s);
    case "started": {
      const base = s ?? fresh(ev.root, null, null);
      return {
        ...base,
        phase: "scanning",
        root: ev.root || base.root,
        counts: {
          clipsDone: 0,
          clipsTotal: ev.clipsTotal,
          filesDone: 0,
          filesTotal: ev.filesTotal,
          bytesDone: 0,
          bytesToCopy: ev.bytesToCopy,
        },
        result: null,
        processing: null,
        message: null,
      };
    }
    case "progress": {
      if (!s) return null;
      const counts: ImportCounts = {
        clipsDone: ev.clipsDone ?? s.counts.clipsDone,
        clipsTotal: ev.clipsTotal ?? s.counts.clipsTotal,
        filesDone: ev.filesDone,
        filesTotal: ev.filesTotal,
        bytesDone: ev.bytesDone,
        bytesToCopy: ev.bytesToCopy,
      };
      const secs = (ev.elapsedMs ?? 0) / 1000;
      // A speed needs a few seconds of copying; before that the estimate jumps around.
      const speed = secs >= 3 && ev.bytesDone > 0 ? ev.bytesDone / secs : null;
      const left = Math.max(0, ev.bytesToCopy - ev.bytesDone);
      return {
        ...s,
        phase: ev.phase === "verifying" ? "verifying" : "copying",
        counts,
        current: ev.current || s.current,
        speed,
        etaS: speed ? left / speed : null,
      };
    }
    case "pausedForSpace":
      return s ? { ...s, phase: "paused", message: ev.message } : null;
    case "failed": {
      const base = s ?? fresh("", null, null);
      return {
        ...base,
        phase: isDisconnect(ev.error) ? "disconnected" : "failed",
        message: ev.error,
        speed: null,
        etaS: null,
      };
    }
    case "finished": {
      const m = ev.summary;
      const base = s ?? fresh(m.root ?? "", null, null);
      return {
        ...base,
        phase: "done",
        counts: { ...base.counts, clipsDone: base.counts.clipsTotal },
        current: null,
        speed: null,
        etaS: null,
        result: {
          imported: m.clipsNew,
          alreadyHad: m.clipsExisting ?? 0,
          deletedSkipped: m.clipsDeletedSkipped ?? 0,
          broughtBack: m.clipsUndeleted ?? 0,
          filesCopied: m.filesCopied,
          deletedSkippedIds: m.deletedSkippedIds ?? [],
        },
        processing:
          m.clipsNew > 0
            ? { clips: m.clipsNew, jobsPending: 0, jobsFailed: 0, ready: false }
            : null,
      };
    }
    case "processing":
      if (!s || s.phase !== "done") return s;
      return {
        ...s,
        processing: {
          clips: ev.clips,
          jobsPending: ev.jobsPending,
          jobsFailed: ev.jobsFailed,
          ready: false,
        },
      };
    case "ready":
      if (!s || s.phase !== "done") return s;
      return {
        ...s,
        processing: {
          clips: ev.clips,
          jobsPending: 0,
          jobsFailed: ev.failedJobs ?? 0,
          ready: true,
        },
      };
  }
}

export function replayImport(events: IngestEvent[]): ImportState | null {
  return events.reduce<ImportState | null>(reduceImport, null);
}

/** Running: the card is being read. */
export function isBusy(s: ImportState | null): boolean {
  return s != null && ["detected", "scanning", "copying", "verifying"].includes(s.phase);
}

/** One short line for the header chip; `short` is for a narrow window. */
export function chipText(s: ImportState): { long: string; short: string } {
  const c = s.counts;
  const of =
    c.clipsTotal > 0 ? `${Math.min(c.clipsDone + 1, c.clipsTotal)} of ${c.clipsTotal}` : "";
  switch (s.phase) {
    case "detected":
      return { long: s.resumed ? "Resuming…" : "Found, starting…", short: "Starting" };
    case "scanning":
      return { long: "Checking what's new…", short: "Checking" };
    case "copying":
      return { long: of ? `Copying ${of} clips` : "Copying", short: of || "Copying" };
    case "verifying":
      return { long: of ? `Verifying ${of} clips` : "Verifying", short: of || "Verifying" };
    case "done":
      return {
        long: s.removable ? "Done — safe to unplug" : "Import done",
        short: "Done",
      };
    case "disconnected":
      return { long: "Disconnected — plug back in to resume", short: "Disconnected" };
    case "paused":
      return { long: "Paused: not enough space", short: "Paused" };
    case "failed":
      return { long: "Import stopped", short: "Stopped" };
  }
}

/** What a screen reader hears, once per state change (never per byte). */
export function announcement(s: ImportState | null): string {
  if (!s) return "";
  switch (s.phase) {
    case "detected":
      return s.resumed
        ? `${s.source} is back. Resuming the import.`
        : `Importing from ${s.source}.`;
    case "scanning":
    case "copying":
    case "verifying":
      return ""; // stays as "Importing from …"
    case "done": {
      const n = s.result?.imported ?? 0;
      const what = n === 1 ? "1 new clip" : `${n} new clips`;
      return s.removable
        ? `Import from ${s.source} done: ${what}. Safe to unplug.`
        : `Import from ${s.source} done: ${what}.`;
    }
    case "disconnected":
      return `${s.source} was disconnected. Plug it back in to resume; nothing is lost.`;
    case "paused":
      return `Import from ${s.source} paused: not enough space.`;
    case "failed":
      return `Import from ${s.source} stopped.`;
  }
}
