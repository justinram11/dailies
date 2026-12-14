// Dev-only backend for `pnpm dev:mobile` (never in the built app): the desktop's synthetic
// clips grouped into days, generated SVG sprites, an identity LUT and simulated exports.
// `PHONE_SAMPLE=<path to an .mp4>` makes every clip play that file, so the player and the
// LUT canvas can be checked without a library.
import { mockMediaUrl, syntheticClips } from "../mock";
import type {
  Backend,
  ClipDetail,
  DayEntry,
  DayView,
  Estimate,
  ExportBody,
  LibraryClip,
  LooksView,
  PhoneExport,
} from "./api";

const sample = import.meta.env.VITE_PHONE_SAMPLE as string | undefined;

const all: LibraryClip[] = syntheticClips(160).map((c) =>
  sample ? { ...c, playable: "proxy", proxyW: 1920, proxyH: 1080, proxyFps: 30, proxyRev: "s" } : c,
);

const looks: LooksView = {
  luts: [],
  resolved: {
    dlog: { standard: "DLog_to_Rec709.cube", vivid: "DLog_to_Rec709_vivid.cube" },
    dlog2: { standard: "DLog2_to_Rec709.cube", vivid: null },
  },
  selected: { dlog: "standard", dlog2: "standard" },
  viewerRec709: true,
};

const SUMMARIES = [
  "Morning at the harbour, then a long walk along the coast path with Ana. Boats, gulls and a windy picnic.",
  "Market day in town. Street food, a busker and the drive home at dusk.",
  null,
  "Rain most of the day; a few shots from the window and the evening at the pub.",
];

function wait<T>(v: T, ms = 120): Promise<T> {
  return new Promise((r) => setTimeout(() => r(structuredClone(v)), ms));
}

function dayClips(date: string): LibraryClip[] {
  return all
    .filter((c) => c.localDate === date)
    .sort((a, b) => (a.startUtc ?? 0) - (b.startUtc ?? 0));
}

const exports = new Map<number, PhoneExport & { t: number }>();
let nextExport = 1;

function estimateOf(b: ExportBody): Estimate {
  const c = all.find((x) => x.id === b.clipId)!;
  const full = c.durationS ?? 0;
  const d = Math.max(0, (b.t1 ?? full) - (b.t0 ?? 0));
  const orig = b.source === "original";
  const k = orig ? Math.min(1, 2160 / Math.min(c.width ?? 1, c.height ?? 1)) : 1080 / 2160;
  const w = Math.round(((c.width ?? 3840) * k) / 2) * 2;
  const h = Math.round(((c.height ?? 2160) * k) / 2) * 2;
  return {
    durationS: d,
    width: w,
    height: h,
    codec: orig ? "hevc" : "h264",
    bytes: Math.round(((orig ? 32 : 12) * 1e6 * d) / 8),
    downloadBytes: orig && c.originalState === "evicted" ? Math.round(150e6 * (full / 10)) : 0,
    ready: true,
  };
}

function tick(e: PhoneExport & { t: number }): PhoneExport {
  if (e.state === "running") {
    const p = Math.min(1, (Date.now() - e.t) / 6000);
    e.progress = p;
    if (p >= 1) {
      e.state = "done";
      e.available = true;
      e.finishedAt = Date.now();
    }
  }
  const { t: _t, ...rest } = e;
  void _t;
  return rest;
}

export const mockBackend: Backend = {
  me: () => wait({ login: "you@example.com", version: "dev" }),
  days: () => {
    const dates = [...new Set(all.map((c) => c.localDate!))].sort().reverse();
    const out: DayEntry[] = dates.map((date, i) => {
      const cs = dayClips(date);
      return {
        date,
        clips: cs.length,
        durationS: cs.reduce((s, c) => s + (c.durationS ?? 0), 0),
        summary: SUMMARIES[i % SUMMARIES.length] ?? null,
        cover: cs.find((c) => c.thumbs) ?? null,
      };
    });
    return wait(out);
  },
  day: (date) => {
    const cs = dayClips(date);
    const mid = cs[Math.floor(cs.length / 2)];
    const v: DayView = {
      date,
      summary: SUMMARIES[0] ?? null,
      clips: cs,
      events:
        cs.length > 6 && mid?.startUtc
          ? [
              {
                id: 1,
                title: "Harbour walk",
                summary: null,
                tStartUtc: cs[0]!.startUtc!,
                tEndUtc: mid.startUtc - 1,
              },
              {
                id: 2,
                title: "Evening in town",
                summary: null,
                tStartUtc: mid.startUtc,
                tEndUtc: cs.at(-1)!.startUtc! + 1,
              },
            ]
          : [],
      highlights: [],
      lines: [],
      segments: [],
    };
    return wait(v);
  },
  clip: (id) => {
    const c = all.find((x) => x.id === id);
    if (!c) return Promise.reject(new Error("no such clip"));
    return wait({ clip: c, detail: { grid: c } as unknown as ClipDetail });
  },
  looks: () => wait(looks),
  search: (q) => {
    const hits = all.slice(0, 12).map((c, i) => ({
      clipId: c.id,
      t0: 2,
      t1: 8,
      seek: 2 + i,
      timecode: `00:00:0${i % 10}`,
      atUtc: c.startUtc,
      score: 1 - i / 20,
      sources: ["caption"],
      signals: ["seen"],
      matches: [],
      partial: false,
      lowConf: false,
      snippet:
        i % 2
          ? [
              { text: "…and then we ", hit: false },
              { text: q, hit: true },
            ]
          : [],
      caption: [
        { text: "A wide view of a harbour at dusk with fishing boats moored along a quay." },
      ],
      speakers: [],
      people: [],
      clip: { ...c },
    }));
    return wait({
      query: { raw: q, chips: [], notes: [] },
      moments: hits,
      total: hits.length,
      offset: 0,
      mode: "text",
      retrievers: [],
      rewritten: false,
      tookMs: 12,
    });
  },
  estimate: (b) => wait(estimateOf(b)),
  startExport: (b) => {
    const est = estimateOf(b);
    const id = nextExport++;
    const c = all.find((x) => x.id === b.clipId)!;
    exports.set(id, {
      t: Date.now() + (est.downloadBytes ? 3000 : 0),
      exportId: id,
      state: "running",
      progress: 0,
      error: null,
      fileName: `${c.originalName.replace(/\.MP4$/i, "")}${b.source === "proxy" ? " (1080p)" : ""}.mp4`,
      available: false,
      bytes: est.bytes,
      width: est.width,
      height: est.height,
      codec: est.codec,
      durationS: est.durationS,
      source: b.source,
      clipId: b.clipId,
      startedAt: Date.now(),
      finishedAt: null,
    });
    return wait(id);
  },
  exports: () => wait([...exports.values()].map(tick).sort((a, b) => b.startedAt - a.startedAt)),
  export: (id) => {
    const e = exports.get(id);
    return e ? wait(tick(e), 60) : Promise.reject(new Error("no such export"));
  },
  deleteExport: (id) => {
    const e = exports.get(id);
    if (e && e.state === "running") {
      e.state = "failed";
      e.error = "cancelled from the phone";
    } else if (e) {
      e.available = false;
    }
    return wait(undefined);
  },
  mediaUrl: (kind, name) =>
    kind === "proxies" && sample
      ? `/m/@fs/${sample.replace(/\\/g, "/")}`
      : mockMediaUrl(kind, name),
  exportFileUrl: () => (sample ? `/m/@fs/${sample.replace(/\\/g, "/")}` : "about:blank"),
};
