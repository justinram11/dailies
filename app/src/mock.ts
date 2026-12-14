// Synthetic backend for running the UI in a plain browser (`pnpm dev`, no Tauri): layout
// work and grid performance checks without a library. `?synthetic=N` sets the clip count
// (default 400). There is no video: thumbnail sprites are generated SVG "footage" (so tiles,
// portrait pillarboxing and hover-scrub can be judged), LUTs are an identity cube, and the
// viewer stage stays empty. A few clips have no thumbnails yet, people, a transcript and
// scenes, so those states are visible too. Never used inside the app.
import type { UnlistenFn } from "@tauri-apps/api/event";
import { mockEmit, mockSettingsInvoke, mockSubscribe } from "./settings/settingsMock";
import { mockIngestRecent } from "./status/importMock";
import type {
  ActionRow,
  ClipDetail,
  ClipPerson,
  ColorProfile,
  DayView,
  DeletedClip,
  DeletePlan,
  FaceGroup,
  FaceRef,
  LibraryClip,
  LineRow,
  LooksView,
  Moment,
  PeopleOverview,
  PersonPage,
  SearchResponse,
  SegmentRow,
  Source,
} from "./api";

/** Small deterministic PRNG so synthetic libraries are the same on every load. */
function rng(seed: number): () => number {
  let s = seed >>> 0;
  return () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = s;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const PEOPLE = [
  { id: 1, name: "Ana Ruiz" },
  { id: 2, name: "Tom Becker" },
  { id: 3, name: null },
];

const PROFILES: ColorProfile[] = ["dlog", "dlog2", "hlg", "rec709", "rec709", "unknown"];

/** `n` synthetic clips over ~n/12 days, newest first, with gaps and overlaps per day. */
export function syntheticClips(n: number, seed = 1): LibraryClip[] {
  const r = rng(seed);
  const out: LibraryClip[] = [];
  const dayMs = 86_400_000;
  const start = Date.UTC(2026, 10, 24);
  let id = 1;
  let day = 0;
  while (out.length < n) {
    const perDay = 3 + Math.floor(r() * 20);
    let t = start - day * dayMs + 8 * 3_600_000 + r() * 2 * 3_600_000;
    for (let i = 0; i < perDay && out.length < n; i++) {
      const dur = 3 + r() * 90;
      const portrait = r() < 0.12;
      const date = new Date(t - 8 * 3_600_000).toISOString().slice(0, 10);
      out.push({
        id,
        originalName: `DJI_SYN_${String(id).padStart(5, "0")}_D.MP4`,
        startUtc: Math.round(t),
        tzOffsetMin: -480,
        localDate: date,
        timeFlag: null,
        durationS: dur,
        fps: r() < 0.2 ? 59.94 : 23.976,
        slowmoFactor: r() < 0.05 ? 4 : null,
        width: portrait ? 1728 : 3840,
        height: portrait ? 3072 : 2160,
        colorProfile: PROFILES[Math.floor(r() * PROFILES.length)] ?? "rec709",
        colorProfileSource: "metadata",
        playable: "none",
        proxyW: null,
        proxyH: null,
        proxyFps: null,
        proxyRev: null,
        thumbs:
          id % 9 === 4
            ? null
            : {
                tileW: portrait ? 180 : 320,
                tileH: portrait ? 320 : 180,
                cols: 4,
                count: 8,
                posterIndex: 2,
                fps: 23.976,
                frames: Array.from({ length: 8 }, (_, k) => Math.round((k + 0.5) * dur * 3)),
                look: "standard",
                rev: "mock",
              },
        backup:
          (["backed_up", "backed_up", "backed_up", "partial", "pending"] as const)[
            Math.floor(r() * 5)
          ] ?? "pending",
        // The oldest backed-up clips are evicted (P9-T4): cloud badge in the grid.
        originalState: day < 3 && id % 2 === 0 ? "evicted" : "present",
        hasSpeech: id % 3 === 0,
        people: id % 4 === 0 ? PEOPLE.slice(0, 1 + (id % 3)) : [],
        pinned: id % 9 === 0,
      });
      id++;
      // Mostly gaps, sometimes an overlap (two cameras).
      t += (r() < 0.15 ? dur * 0.5 : dur + 30 + r() * 1800) * 1000;
    }
    day++;
  }
  return out.sort((a, b) => (b.startUtc ?? 0) - (a.startUtc ?? 0));
}

let cache: LibraryClip[] | null = null;
function clips(): LibraryClip[] {
  if (!cache) {
    const n = Number(new URLSearchParams(window.location.search).get("synthetic") ?? 400);
    cache = syntheticClips(Number.isFinite(n) && n > 0 ? n : 400);
  }
  return cache;
}

/** The clips still in the library (not deleted in the preview). */
function liveClips(): LibraryClip[] {
  return clips().filter((c) => !mockDeleted.has(c.id));
}

const looks: LooksView = {
  luts: [],
  resolved: {
    dlog: { standard: "DLog_to_Rec709.cube", vivid: "DLog_to_Rec709_vivid.cube" },
    dlog2: { standard: "DLog2_to_Rec709.cube", vivid: null },
  },
  selected: { dlog: "standard", dlog2: "standard" },
  viewerRec709: true,
};

/** One SVG sprite per clip: a flat "landscape" whose sun moves from tile to tile. */
const sprites = new Map<number, string>();
function spriteSvg(c: LibraryClip): string {
  const t = c.thumbs;
  if (!t) return "";
  const r = rng(c.id * 7919);
  const hue = Math.floor(r() * 360);
  const horizon = 0.45 + r() * 0.25;
  const rows = Math.ceil(t.count / t.cols);
  let body = "";
  for (let i = 0; i < t.count; i++) {
    const x = (i % t.cols) * t.tileW;
    const y = Math.floor(i / t.cols) * t.tileH;
    const sun = x + ((i + 0.5) / t.count) * t.tileW;
    body +=
      `<rect x="${x}" y="${y}" width="${t.tileW}" height="${t.tileH}" fill="url(#s)"/>` +
      `<circle cx="${sun}" cy="${y + t.tileH * horizon * 0.55}" r="${t.tileH * 0.07}" fill="hsl(45 80% 88%)"/>` +
      `<rect x="${x}" y="${y + t.tileH * horizon}" width="${t.tileW}" height="${t.tileH * (1 - horizon)}" fill="hsl(${(hue + 150) % 360} 22% ${22 + (i % 3) * 2}%)"/>`;
  }
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" width="${t.cols * t.tileW}" height="${rows * t.tileH}" viewBox="0 0 ${t.cols * t.tileW} ${rows * t.tileH}" preserveAspectRatio="none">` +
    `<defs><linearGradient id="s" x1="0" y1="0" x2="0" y2="1">` +
    `<stop offset="0" stop-color="hsl(${hue} 35% 42%)"/><stop offset="1" stop-color="hsl(${(hue + 30) % 360} 40% 72%)"/>` +
    `</linearGradient></defs>${body}</svg>`
  );
}

const IDENTITY_CUBE = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";

/** Media URLs in the browser preview: data URLs for sprites and LUTs, nothing for video. */
export function mockMediaUrl(kind: string, name: string): string {
  if (kind === "thumbs") {
    const id = parseInt(name, 10);
    let url = sprites.get(id);
    if (url == null) {
      const c = clips().find((x) => x.id === id);
      url = c ? `data:image/svg+xml,${encodeURIComponent(spriteSvg(c))}` : "";
      sprites.set(id, url);
    }
    return url;
  }
  if (kind === "luts") return `data:text/plain,${encodeURIComponent(IDENTITY_CUBE)}`;
  if (kind === "faces") {
    return `data:image/svg+xml,${encodeURIComponent(faceSvg(parseInt(name, 10)))}`;
  }
  return "about:blank";
}

/** Made-up scene captions for the browser preview, in the length and tone of real ones:
 * one to three sentences, eight to ten tags. */
const MOCK_SCENES: { caption: string; tags: string[] }[] = [
  {
    caption:
      "A wide view of a harbour at dusk with fishing boats moored along a concrete quay. Two people walk toward the water while the street lights come on behind them.",
    tags: ["harbour", "dusk", "boats", "quay", "street lights", "people", "walking", "outdoor"],
  },
  {
    caption: "A close-up of two hands resting on a wet metal railing above the water.",
    tags: ["hands", "railing", "close-up", "water", "metal", "rain", "evening", "detail"],
  },
  {
    caption:
      "A slow pan over the water toward the far side of the harbour, where a white ferry is leaving the pier. A gull crosses the frame from the left. The sky behind the hills is orange.",
    tags: ["water", "harbour", "ferry", "pier", "gull", "sunset", "hills", "pan", "sky", "boats"],
  },
];

function detailOf(c: LibraryClip): ClipDetail {
  const dur = c.durationS ?? 10;
  const talk = c.hasSpeech === true;
  const lines: LineRow[] = talk
    ? [
        "Okay, we're rolling.",
        "Can you move a little to the left? The light is better there.",
        "Perfect, hold it.",
        "Let's do one more, a bit slower this time, and then we can walk down to the harbour before the light goes.",
      ].map((text, i) => ({
        clipId: c.id,
        t0: (i * dur) / 4,
        t1: ((i + 1) * dur) / 4,
        text,
        speaker: i % 2 ? "Ana Ruiz" : "Speaker 1",
        speakerId: i % 2 ? 2 : 1,
        channel: null,
        lowConf: i === 3,
      }))
    : [];
  // Every fifth talking clip has a scene the VLM hasn't reached yet.
  const segments: SegmentRow[] = talk
    ? MOCK_SCENES.map((scene, i) => {
        const pending = i === 2 && c.id % 5 === 0;
        return {
          clipId: c.id,
          t0: (i * dur) / MOCK_SCENES.length,
          t1: ((i + 1) * dur) / MOCK_SCENES.length,
          kind: "scene",
          caption: pending ? null : scene.caption,
          tagsJson: pending ? null : JSON.stringify(scene.tags),
          notable: i === 0,
        };
      })
    : [];
  const size = Math.round(dur * 12.5e6);
  return {
    clip: {
      id: c.id,
      originalName: c.originalName,
      cardId: 1,
      cameraModel: "Osmo Pocket 4 Pro",
      startUtc: c.startUtc,
      tzOffsetMin: c.tzOffsetMin,
      localDate: c.localDate,
      timeSource: "camera",
      timeFlag: c.timeFlag,
      durationS: c.durationS,
      fps: c.fps,
      captureFps: c.slowmoFactor ? (c.fps ?? 24) * c.slowmoFactor : c.fps,
      slowmoFactor: c.slowmoFactor,
      width: c.width,
      height: c.height,
      colorProfile: c.colorProfile,
      colorProfileSource: c.colorProfileSource,
      colorProfileRaw: c.colorProfile === "unknown" ? null : c.colorProfile,
      iso: 200,
      shutter: "1/50",
      wb: 5600,
      files: 3,
      bytes: size,
    },
    grid: c,
    extra: {
      lens: null,
      audioSetup: talk ? "one_mic" : "builtin",
      serial: "SYN0001",
      codec: "hevc",
      bitDepth: 10,
      pinned: c.id % 7 === 0,
    },
    proxy: null,
    files: [
      {
        id: 1,
        role: "original",
        name: c.originalName,
        path: `originals/${c.originalName}`,
        size,
        localState: c.originalState ?? "present",
        verified: c.backup === "backed_up" || c.originalState === "evicted",
      },
      {
        id: 2,
        role: "lrf",
        name: c.originalName.replace(".MP4", ".LRF"),
        path: "",
        size: Math.round(dur * 0.6e6),
        localState: c.originalState ?? "present",
        verified: c.backup !== "pending" || c.originalState === "evicted",
      },
      {
        id: 3,
        role: "audio",
        name: `${c.id}.flac`,
        path: "",
        size: Math.round(dur * 16e3),
        localState: "present",
        verified: false,
      },
    ],
    raw: { note: "synthetic clip", id: c.id },
    segments,
    lines,
    people: c.people,
    audio: {
      source: c.slowmoFactor ? "aac" : "mp4",
      setup: talk ? "one_mic" : "builtin",
      channels: 1,
      kept: talk ? "left" : "mix",
      durationS: dur / (c.slowmoFactor ?? 1),
      timeScale: c.slowmoFactor ?? 1,
    },
    transcript: {
      language: talk ? "en" : null,
      speechS: talk ? dur * 0.8 : 0,
      lines: lines.length,
      words: lines.reduce((n, l) => n + l.text.split(" ").length, 0),
      dropped: 0,
      model: "ggml-large-v3-turbo",
    },
    speakers: talk
      ? [
          {
            id: 1,
            label: "Speaker 1",
            person: null,
            personId: null,
            voiceClusterId: 21,
            channel: null,
            speechS: dur * 0.4,
            turns: 2,
            lines: 2,
          },
          {
            id: 2,
            label: "Speaker 2",
            person: "Ana Ruiz",
            personId: 1,
            voiceClusterId: 20,
            channel: null,
            speechS: dur * 0.4,
            turns: 2,
            lines: 2,
          },
        ]
      : [],
    cast: mockCast(c),
  };
}

/** Browser-preview search: every word must appear in a synthetic transcript line (see
 * `detailOf`), else lines with some of the words come back as partial matches. A few
 * filters become chips (`slow-mo`, `d-log` / `d-log2` / `hlg` / `rec709`, `has:speech`,
 * `today`); `with:Name` / `@Name` gives the unknown-person note. `?searchDelay=<ms>` and
 * `?searchFail=1` in the URL show the loading and error states. M4: scene captions are
 * searched too ("seen" / "caption"; a line and its scene matching together give one moment
 * with both), a 3+ word query asked again with `rewrite` drops the words nothing has and
 * comes back `rewritten` (`water at golden hour`), and `?searchWarm=1` answers the first
 * ask of each query without the scene matches and with `warming`. Enough to look at every
 * state of the search panel; the real parser and ranking are in the Rust crate. */
const MOCK_FILTERS: {
  re: RegExp;
  chip: (m: RegExpMatchArray) => { kind: string; label: string };
  keep?: (c: LibraryClip, m: RegExpMatchArray) => boolean;
}[] = [
  {
    re: /\bslow[- ]?mo\b/i,
    chip: () => ({ kind: "slowmo", label: "Slow motion" }),
    keep: (c) => (c.slowmoFactor ?? 0) > 1,
  },
  {
    re: /\b(d-?log2|d-?log|hlg|rec\.?709)\b/i,
    chip: (m) => {
      const k = (m[1] ?? "").toLowerCase().replace(/[-.]/g, "");
      return {
        kind: "profile",
        label: { dlog: "D-Log", dlog2: "D-Log2", hlg: "HLG" }[k] ?? "Rec.709",
      };
    },
    keep: (c, m) => c.colorProfile === (m[1] ?? "").toLowerCase().replace(/[-.]/g, ""),
  },
  {
    re: /\bhas:speech\b/i,
    chip: () => ({ kind: "speech", label: "Speech" }),
    keep: (c) => c.hasSpeech === true,
  },
  {
    re: /\btoday\b/i,
    chip: () => ({ kind: "date", label: "Nov 24, 2026" }),
    keep: (c) => c.localDate === clips()[0]?.localDate,
  },
  // An unknown name: a note, no chip, no filtering (as the real parser does).
  { re: /(?:\bwith:|@)(\w+)/i, chip: () => ({ kind: "", label: "" }) },
];

/** Queries already answered once with `?searchWarm=1` (the second ask has the models). */
const warmed = new Set<string>();

function mockSearch(query: string, limit: number, rewrite: boolean): SearchResponse {
  const cold =
    new URLSearchParams(window.location.search).has("searchWarm") && !warmed.has(query.trim());
  warmed.add(query.trim());
  let rest = query.trim();
  const chips: SearchResponse["query"]["chips"] = [];
  const notes: string[] = [];
  const keeps: ((c: LibraryClip) => boolean)[] = [];
  for (const f of MOCK_FILTERS) {
    const m = rest.match(f.re);
    if (!m) continue;
    rest = rest.replace(m[0], " ");
    const chip = f.chip(m);
    if (chip.kind) chips.push({ ...chip, source: m[0] });
    else
      notes.push(
        `No one called “${m[1]}” yet: people are named in the People view (face and voice recognition, M5). Showing everyone.`,
      );
    const keep = f.keep;
    if (keep) keeps.push((c) => keep(c, m));
  }
  const typed = rest.toLowerCase().split(/\s+/).filter(Boolean);
  // The "LLM rewrite": keep the words something in the library has.
  const corpus = [...MOCK_SCENES.map((x) => x.caption), "rolling light perfect slower walk"]
    .join(" ")
    .toLowerCase();
  const known = typed.filter((w) => w.length > 3 && corpus.split(/\W+/).includes(w));
  const rewritten = rewrite && typed.length >= 3 && known.length > 0 && known.length < typed.length;
  const words = rewritten ? known : typed;
  const esc = words.map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  const full: Moment[] = [];
  const some: Moment[] = [];
  for (const c of liveClips()) {
    if (!keeps.every((k) => k(c))) continue;
    const base = {
      clipId: c.id,
      atUtc: c.startUtc,
      score: 1,
      partial: false,
      people: (c.people ?? []).map((p) => p.name ?? "").filter(Boolean),
      clip: {
        originalName: c.originalName,
        localDate: c.localDate,
        startUtc: c.startUtc,
        tzOffsetMin: c.tzOffsetMin,
        durationS: c.durationS,
        colorProfile: c.colorProfile,
        slowmoFactor: c.slowmoFactor,
        width: c.width,
        height: c.height,
      },
    };
    if (!words.length) {
      if (chips.length) {
        full.push({
          ...base,
          t0: 0,
          t1: c.durationS ?? 0,
          seek: 0,
          timecode: "00:00:00.000",
          sources: ["clip"],
          signals: [],
          matches: [],
          lowConf: false,
          caption: [],
          snippet: c.hasSpeech ? [{ text: "Okay, we're rolling." }] : [],
          speakers: [],
        });
      }
      continue;
    }
    const detail = detailOf(c);
    const mark = (text: string) =>
      text
        .split(new RegExp(`(${esc.join("|")})`, "i"))
        .filter(Boolean)
        .map((t) => ({ text: t, hit: words.includes(t.toLowerCase()) }));
    const capHas = (g: SegmentRow) =>
      !cold && words.every((w) => (g.caption ?? "").toLowerCase().includes(w));
    // Scenes already shown under a line that matched too.
    const both = new Set<SegmentRow>();
    for (const l of detail.lines) {
      const text = l.text.toLowerCase();
      const found = words.filter((w) => text.includes(w)).length;
      if (!found) continue;
      const scene =
        found === words.length
          ? detail.segments.find((g) => l.t0 < g.t1 && l.t1 > g.t0 && capHas(g))
          : undefined;
      if (scene) both.add(scene);
      (found === words.length ? full : some).push({
        ...base,
        partial: found < words.length,
        t0: l.t0,
        t1: l.t1,
        seek: Math.max(0, l.t0 - 0.25),
        timecode: new Date(l.t0 * 1000).toISOString().slice(11, 23),
        sources: scene ? ["transcript", "caption"] : ["transcript"],
        signals: scene ? ["said", "caption"] : ["said"],
        matches: [{ source: "transcript", rank: 1, score: 1 }],
        caption: scene ? mark(scene.caption ?? "") : [],
        lowConf: l.lowConf,
        snippet: mark(l.text),
        speakers: l.speaker ? [l.speaker] : [],
      });
    }
    // Scenes whose caption has every word: "seen" matches with the caption as the text.
    for (const g of detail.segments) {
      if (!capHas(g) || both.has(g)) continue;
      // The picture alone matched in the last scene: "Seen", caption without marked words.
      const imageOnly = g === detail.segments[detail.segments.length - 1] && c.id % 2 === 0;
      full.push({
        ...base,
        t0: g.t0,
        t1: g.t1,
        seek: g.t0,
        timecode: new Date(g.t0 * 1000).toISOString().slice(11, 23),
        sources: imageOnly ? ["image_vec"] : ["caption", "image_vec"],
        signals: imageOnly ? ["seen"] : ["seen", "caption"],
        matches: [{ source: imageOnly ? "image_vec" : "caption", rank: 1, score: 1 }],
        caption: imageOnly ? [{ text: g.caption ?? "" }] : mark(g.caption ?? ""),
        lowConf: false,
        snippet: [],
        speakers: [],
      });
    }
  }
  // Like the real engine: the any-word matches only fill in when few lines have every word.
  const moments = full.length < 5 ? [...full, ...some] : full;
  return {
    query: { raw: query, chips, notes },
    moments: moments.slice(0, limit),
    total: moments.length,
    offset: 0,
    mode: words.length ? "text" : chips.length ? "filters" : "empty",
    retrievers: ["mock"],
    rewritten,
    rewrite: rewritten
      ? { text: known.join(" "), visual: "a harbour at sunset, low warm light on the water" }
      : null,
    warming: cold && words.length ? ["text", "image"] : [],
    tookMs: 1,
  };
}

export async function mockInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const a = args ?? {};
  if (cmd === "search") {
    const params = new URLSearchParams(window.location.search);
    const delay = Number(params.get("searchDelay") ?? 0);
    if (delay > 0) await new Promise((r) => window.setTimeout(r, delay));
    if (params.has("searchFail")) throw new Error("The search index could not be read.");
  }
  const v = ((): unknown => {
    switch (cmd) {
      case "status":
        return {
          version: "mock",
          baseUrl: "http://127.0.0.1:0",
          library: "(synthetic)",
          paused: false,
          running: 0,
          jobs: { queued: 0, running: 0, done: 0, failed: 0 },
          demoEnabled: false,
        };
      case "media_access":
        return {
          baseUrl: "http://127.0.0.1:0",
          token: "mock",
          selftest: null,
          selftestViewer: false,
          selftestDemo: false,
        };
      case "library_clips":
        return liveClips();
      case "library_clip":
        return clips().find((c) => c.id === a.id) ?? null;
      case "day_view": {
        const dayClips = liveClips()
          .filter((c) => c.localDate === a.date)
          .sort((x, y) => (x.startUtc ?? 0) - (y.startUtc ?? 0));
        // Synthetic events, summary and highlights (P5-T5) in the length of the real ones
        // (made up for the browser preview). Every fourth day has no story yet; a day of
        // one clip has a single event.
        const story = dayClips.length > 0 && Number(String(a.date).slice(-2)) % 4 !== 0;
        const split = Math.ceil(dayClips.length / 2);
        const span = (list: LibraryClip[]) => {
          const z = list[list.length - 1];
          return {
            tStartUtc: list[0]?.startUtc ?? 0,
            tEndUtc: (z?.startUtc ?? 0) + (z?.durationS ?? 0) * 1000,
          };
        };
        const events: DayView["events"] = [];
        if (story) {
          events.push({
            id: 1,
            title: "Walk along the harbour",
            summary:
              "A walk along the harbour front at dusk, with fishing boats moored along the quay and a white ferry leaving the pier. Two people stop at a wet metal railing above the water and look out toward the hills. The street lights come on behind them as the sky turns orange.",
            ...span(dayClips.slice(0, split)),
          });
          if (dayClips.length > split) {
            events.push({
              id: 2,
              title: "Dinner at the fish restaurant",
              summary:
                "The footage moves indoors to a small restaurant with a long wooden table set for six. Plates of grilled fish and bread are passed around while someone tests a microphone at the end of the table.",
              ...span(dayClips.slice(split)),
            });
          }
        }
        const day: DayView = {
          date: String(a.date),
          summary: story
            ? "In the late afternoon, a walk along the harbour front as the light went, past moored fishing boats and a ferry leaving the pier. Later, the footage moved indoors for dinner at a long table, with some microphone testing between courses."
            : null,
          clips: dayClips,
          events,
          highlights: story
            ? dayClips.slice(0, 3).map((c, i) => ({
                clipId: c.id,
                t0: i * 2,
                t1: Math.min(i * 2 + 5, c.durationS ?? 5),
                caption: MOCK_SCENES[i % MOCK_SCENES.length]?.caption ?? null,
              }))
            : [],
          lines: [],
          segments: [],
        };
        return day;
      }
      case "clip_detail": {
        const c = clips().find((x) => x.id === a.id);
        return c ? detailOf(c) : null;
      }
      case "search":
        return mockSearch(String(a.query ?? ""), Number(a.limit ?? 50), a.rewrite === true);
      case "search_warm":
        return null;
      case "looks":
        return looks;
      case "list_jobs":
      case "list_clips":
      case "list_ingests":
        return [];
      case "start_on_login":
        return false;
      case "backup_status":
        return mockBackupStatus();
      case "storage_set_eviction":
        mockEviction = a.enabled === true && a.confirm === true;
        return {
          enabled: mockEviction,
          applied: a.enabled !== true || a.confirm === true,
          plan: { ...mockBackupStatus().storage, enabled: a.enabled === true },
        };
      case "storage_set_threshold":
        return mockBackupStatus().storage;
      case "storage_check":
        return null;
      case "download_originals":
        return {
          clips: (a.clips as number[]) ?? [],
          filesDownloaded: 2,
          bytesDownloaded: 2.1e9,
          alreadyLocal: [],
          failures: [],
        };
      case "set_keep_local":
        return 1;
      case "curation_lists": {
        const v = mockCurationView(0);
        return { all_tags: v.all_tags, all_collections: v.all_collections };
      }
      case "delete_plan":
        return mockDeletePlan((a.clipIds as number[]) ?? [], a.purge === true);
      case "delete_clips":
        return mockDeleteClips(
          (a.clipIds as number[]) ?? [],
          a.purge === true,
          (a.confirmUnbacked as string | null) ?? null,
        );
      case "deleted_clips":
        return mockDeletedClips();
      case "restore_clips":
        return mockRestore((a.clipIds as number[]) ?? []);
      case "ingest_recent":
        return mockIngestRecent();
      case "import_folder":
        mockImport(String(a.path ?? ""), a.includeDeleted === true);
        return null;
      default:
        return mockPeopleInvoke(cmd, a) ?? mockSettingsInvoke(cmd, a) ?? null;
    }
  })();
  return v as T;
}

let mockEviction = false;

/** A backup that is mostly done, with low disk space (the P9-T6 dashboard in a browser).
 * `?backup=off` shows no backup connected, `?backup=ok` everything backed up with room on
 * the drive, `?backup=error` an expired sign-in with failing uploads. */
function mockBackupStatus() {
  const base = mockBackupBusy();
  const variant = new URLSearchParams(window.location.search).get("backup");
  const now = Date.now();
  const roomy = {
    ...base.storage,
    enabled: mockEviction,
    freeBytes: 820e9,
    belowThreshold: false,
    wouldEvict: [],
    wouldFreeBytes: 0,
  };
  if (variant === "off")
    return {
      ...base,
      configured: false,
      remote: "",
      remoteType: "",
      clientId: "",
      scope: "",
      running: false,
      counts: {
        ...base.counts,
        filesVerified: 0,
        filesPending: 0,
        filesFailing: 0,
        bytesPending: 0,
        clipsBackedUp: 0,
      },
      etaS: null,
      speedBps: null,
      lastCycleAt: null,
      lastSnapshot: null,
      lastSnapshotAt: null,
      alerts: [],
      storage: {
        ...roomy,
        enabled: false,
        evictableClips: 0,
        evictableBytes: 0,
        next: [],
        blocked: { ...base.storage.blocked, notBackedUp: 690 },
        evictedClips: 0,
        evictedBytes: 0,
      },
      storageLog: [],
    };
  if (variant === "ok")
    return {
      ...base,
      running: false,
      counts: {
        ...base.counts,
        filesVerified: base.counts.filesTotal,
        filesPending: 0,
        filesFailing: 0,
        bytesPending: 0,
        clipsBackedUp: base.counts.clipsTotal,
      },
      etaS: null,
      lastSnapshotAt: now - 40 * 60e3,
      alerts: [],
      storage: { ...roomy, blocked: { ...base.storage.blocked, notBackedUp: 0, pendingJobs: 0 } },
    };
  if (variant === "error")
    return {
      ...base,
      running: false,
      etaS: null,
      speedBps: null,
      lastError: "401 invalid_grant: token has been expired or revoked",
      lastCycleAt: now - 26 * 3600e3,
      alerts: [
        ...base.alerts,
        {
          kind: "token_invalid",
          message:
            "Google no longer accepts the saved sign-in. Sign in again to continue the backup; nothing already uploaded is lost.",
          firstAt: now - 26 * 3600e3,
          lastAt: now - 5 * 60e3,
        },
      ],
    };
  return base;
}

function mockBackupBusy() {
  const GB = 1e9;
  const now = Date.now();
  const next = clips()
    .filter((c) => c.originalState === "present" && c.backup === "backed_up")
    .slice(-12)
    .reverse()
    .map((c, i) => ({
      clipId: c.id,
      name: c.originalName,
      localDate: c.localDate,
      startUtc: c.startUtc,
      bytes: Math.round((1.5 + (i % 4)) * GB),
      files: 2,
    }));
  const would = next.slice(0, 5);
  const wouldGb = Math.round(would.reduce((s, c) => s + c.bytes, 0) / 1e8) / 10;
  return {
    configured: true,
    remote: "dailies-gdrive:Dailies",
    remoteType: "drive",
    clientId: "123-example.apps.googleusercontent.com",
    scope: "drive.file",
    running: true,
    counts: {
      filesTotal: 2140,
      filesVerified: 2071,
      filesPending: 69,
      filesFailing: 2,
      bytesTotal: 1830 * GB,
      bytesPending: 41.5 * GB,
      clipsTotal: 690,
      clipsBackedUp: 668,
    },
    etaS: (41.5 * GB) / 6.2e6,
    speedBps: 6.2e6,
    lastCycleAt: now - 4 * 60e3,
    lastSnapshot: "library/db/library-20261125T030000000Z.sqlite.zst",
    lastSnapshotAt: now - 9 * 3600e3,
    lastError: null,
    alerts: [
      {
        kind: "low_disk",
        message: mockEviction
          ? "Low disk space: 140 GB free on the library drive, below the 300 GB threshold. Eviction is on but can free only 92 GB (the rest isn't backed up yet, or is pinned, starred or in a collection)."
          : `Low disk space: 140 GB free on the library drive, below the 300 GB threshold. Turning on \u201cFree up space automatically\u201d (Settings \u2192 Storage) would free ${wouldGb} GB now (5 clips whose originals are verified in the backup).`,
        firstAt: now - 3600e3,
        lastAt: now - 60e3,
      },
    ],
    storage: {
      enabled: mockEviction,
      freeBytes: 140 * GB,
      totalBytes: 2000 * GB,
      thresholdBytes: 300 * GB,
      minFreePercent: 15,
      minFreeBytes: 200 * GB,
      belowThreshold: true,
      evictableClips: next.length,
      evictableBytes: next.reduce((s, c) => s + c.bytes, 0),
      wouldEvict: would,
      wouldFreeBytes: would.reduce((s, c) => s + c.bytes, 0),
      next,
      blocked: {
        pinned: 3,
        starred: 12,
        inCollection: 4,
        pendingJobs: 9,
        notBackedUp: 22,
        outputsNotCurrent: 1,
        recentlyDownloaded: 0,
      },
      evictedClips: 41,
      evictedBytes: 388 * GB,
    },
    lastEviction: null,
    lastEvictionAt: null,
    storageLog: [
      {
        at: now - 2 * 86400e3,
        action: "evict",
        clipId: 3,
        path: "originals/2026/2026-11-01/DJI_0003.MP4",
        size: 3.2 * GB,
      },
      {
        at: now - 86400e3,
        action: "rehydrate",
        clipId: 5,
        path: "originals/2026/2026-11-01/DJI_0005.MP4",
        size: 2.4 * GB,
      },
    ],
  };
}

export async function mockListen<T>(
  event: string,
  cb: (e: { payload: T }) => void,
): Promise<UnlistenFn> {
  // Only the settings mock emits anything in the browser preview (model downloads).
  return mockSubscribe(event, cb as (e: { payload: unknown }) => void);
}

// ---- People (P6) in the browser preview ----

/** A face crop stand-in: a round "face" on a coloured background. */
function faceSvg(id: number): string {
  const hue = (id * 67) % 360;
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">` +
    `<rect width="128" height="128" fill="hsl(${hue} 25% 30%)"/>` +
    `<ellipse cx="64" cy="70" rx="34" ry="42" fill="hsl(28 45% ${55 + (id % 4) * 5}%)"/>` +
    `<path d="M30 52c4-30 64-30 68 0-8-10-60-10-68 0z" fill="hsl(${(hue + 200) % 360} 30% 18%)"/>` +
    `<circle cx="50" cy="66" r="4" fill="#222"/><circle cx="78" cy="66" r="4" fill="#222"/>` +
    `<path d="M52 92q12 8 24 0" stroke="#5a2a2a" stroke-width="3" fill="none"/></svg>`
  );
}

function mockFace(track: number, clip: number, person: number | null = null): FaceRef {
  return {
    track_id: track,
    clip_id: clip,
    t: 2 + (track % 5),
    t0: 1 + (track % 4),
    t1: 6 + (track % 7),
    thumb: `frames/${clip}/faces/${track}.jpg`,
    quality: 0.4 + (track % 5) / 10,
    max_w: 80 + track * 3,
    suspect: track === 47 ? "screen" : null,
    person_id: person,
    person_source: person ? "face" : null,
    cluster_sim: 0.8,
  };
}

function mockOverview(): PeopleOverview {
  const fresh = new URLSearchParams(window.location.search).has("peopleFresh");
  const card = (id: number, name: string, seen: number, heard: number, op = false) => ({
    person_id: id,
    name,
    is_operator: op,
    cover: seen ? mockFace(id * 10, id, id) : null,
    face_tracks: seen * 3,
    speaker_tracks: heard * 2,
    clips: Math.max(seen, heard) + 1,
    seen_clips: seen,
    heard_clips: heard,
    first_date: "2026-10-02",
    last_date: "2026-11-24",
    source: (seen && heard ? "seen + heard" : seen ? "seen" : "heard") as Source,
  });
  const group = (id: number, n: number, clips: number, suggestion: boolean): FaceGroup => ({
    cluster_id: id,
    tracks: n,
    clips,
    seen_s: n * 6.5,
    first_utc: Date.UTC(2026, 9, 2),
    last_utc: Date.UTC(2026, 10, 24),
    person_id: null,
    person_name: null,
    ignored: false,
    hidden: false,
    assigned_tracks: 0,
    suspect_tracks: id === 13 ? 1 : 0,
    faces: Array.from({ length: Math.min(n, 8) }, (_, i) => mockFace(id * 3 + i + 30, i + 1)),
    suggestion: suggestion ? { person_id: 1, name: "Ana Ruiz", score: 0.41, tracks: 2 } : null,
  });
  return {
    people: fresh
      ? []
      : [card(1, "Ana Ruiz", 14, 9), card(2, "Tom Becker", 6, 0), card(3, "Me", 0, 31, true)],
    face_clusters: [group(11, 12, 7, false), group(12, 5, 3, !fresh), group(13, 1, 1, false)],
    voice_clusters: [
      {
        cluster_id: 21,
        embedding_model: "3dspeaker",
        tracks: 6,
        clips: 5,
        speech_s: 48,
        first_utc: null,
        last_utc: null,
        person_id: null,
        person_name: null,
        is_operator: false,
        assigned_tracks: 0,
        close_mic_share: 0.8,
        sample: { clip_id: 3, speaker_track_id: 5, t0: 1, t1: 4 },
        operator: { clip_share: 0.2, builtin_share: 0.2, score: 0.1 },
      },
    ],
    questions: [
      {
        voice_cluster_id: 21,
        face_cluster_id: 11,
        state: "proposed",
        clips: 4,
        strong_clips: 3,
        mic_clips: 1,
        lip_clips: 2,
        cooccur_clips: 1,
        face_person: null,
        voice_person: null,
        competing: [],
        why: "Seen while this voice speaks in 4 clips (1 by mic, 2 by lip movement, 1 only together)",
        example_clip: 3,
        example_t: 2,
      },
    ],
    operator: fresh
      ? { cluster_id: 22, hint: { score: 0.6, clip_share: 0.7 }, runner_up: 0.2 }
      : null,
    hidden_clusters: 1,
    ignored_clusters: 1,
    small_faces: 23,
    unclustered_faces: 2,
    notice:
      "Face and voice recognition runs on this computer only. Face and voice data (embeddings, exemplars) leave it only inside your library backup in your own Google Drive. The face models (InsightFace SCRFD and ArcFace) are licensed for non-commercial research use only.",
  };
}

function mockPerson(id: number): PersonPage | null {
  const o = mockOverview();
  const c = o.people.find((p) => p.person_id === id);
  if (!c) return null;
  const list = clips().slice(0, 9);
  return {
    card: c,
    notes: null,
    faces: c.seen_clips
      ? Array.from({ length: 9 }, (_, i) => mockFace(id * 10 + i, i + 1, id))
      : [],
    face_clusters: c.seen_clips ? [id + 10] : [],
    voice: {
      person_id: id,
      clusters: [],
      tracks: c.speaker_tracks,
      clips: c.heard_clips,
      speech_s: 120,
      refs: [{}, {}],
    },
    face_refs: c.seen_clips ? 12 : 0,
    appearances: list.map((clip, i) => ({
      clip_id: clip.id,
      clip_name: clip.originalName,
      local_date: clip.localDate,
      start_utc: clip.startUtc,
      tz_offset_min: clip.tzOffsetMin,
      duration_s: clip.durationS,
      source: (c.source ?? "seen") as Source,
      ranges: [
        { t0: 1 + i, t1: 6 + i, source: c.seen_clips ? "seen" : "heard" },
        ...(c.heard_clips ? [{ t0: 8, t1: 11, source: "heard" as const }] : []),
      ],
      face: c.seen_clips ? mockFace(id * 10 + i, clip.id, id) : null,
    })),
    often_with: o.people
      .filter((p) => p.person_id !== id && !p.is_operator)
      .map((p) => ({ person_id: p.person_id, name: p.name, clips: 4 })),
    maybe_faces: c.seen_clips ? [mockFace(90 + id, 4)] : [],
  };
}

let mockAudit = 100;
const mockHistory: ActionRow[] = [
  {
    audit_id: 99,
    at: Date.UTC(2026, 10, 24, 18, 2),
    actor: "ui",
    action: "face.name_cluster",
    summary: "Named a face group Ana Ruiz",
    undone: false,
    undoable: true,
  },
  {
    audit_id: 98,
    at: Date.UTC(2026, 10, 24, 17, 40),
    actor: "ui",
    action: "voice.enrol_operator",
    summary: "Enrolled Me as the camera operator",
    undone: false,
    undoable: true,
  },
];

/** Curation state per clip in the mock (P8-T3). */
const mockCuration = new Map<number, { rating: number | null; tags: string[]; cols: number[] }>();
const mockCollections: { collection_id: number; name: string }[] = [
  { collection_id: 1, name: "Harbour selects" },
];

function mockCurationView(id: number) {
  const c = mockCuration.get(id) ?? { rating: null, tags: [], cols: [] };
  const counts = new Map<string, number>();
  for (const v of mockCuration.values())
    for (const t of v.tags) counts.set(t, (counts.get(t) ?? 0) + 1);
  return {
    clip: {
      rating: c.rating,
      tags: [...c.tags].sort(),
      collections: mockCollections
        .filter((x) => c.cols.includes(x.collection_id))
        .map((x) => [x.collection_id, x.name]),
    },
    all_tags: [...counts].map(([name, clips], i) => ({ tag_id: i + 1, name, clips })),
    all_collections: mockCollections.map((x) => ({
      ...x,
      kind: "manual",
      items: [...mockCuration.values()].filter((v) => v.cols.includes(x.collection_id)).length,
      created_at: 0,
    })),
  };
}

function mockCurate(a: Record<string, unknown>): unknown {
  const act = a.action as Record<string, unknown>;
  if (Array.isArray(act.clip_ids)) {
    // Multi-select (one audit row in the service): every clip at once.
    const ids = act.clip_ids as number[];
    let cid = Number(act.collection_id);
    if (act.kind === "new_collection_with") {
      cid = mockCollections.length + 1;
      mockCollections.push({ collection_id: cid, name: String(act.name ?? "").trim() });
    }
    const toCollection =
      act.kind === "add_many_to_collection" || act.kind === "new_collection_with";
    for (const id of ids) {
      const c = mockCuration.get(id) ?? { rating: null, tags: [], cols: [] };
      if (act.kind === "tag_many")
        for (const n of (act.names as string[]) ?? [])
          if (!c.tags.some((t) => t.toLowerCase() === n.toLowerCase())) c.tags.push(n);
      if (act.kind === "rate_many") c.rating = (act.rating as number | null) ?? null;
      if (toCollection && !c.cols.includes(cid)) c.cols.push(cid);
      mockCuration.set(id, c);
    }
    mockAudit += 1;
    return { audit_id: mockAudit, changed: ids.length };
  }
  const id = Number(act.clip_id);
  const c = mockCuration.get(id) ?? { rating: null, tags: [], cols: [] };
  const name = String(act.name ?? "").trim();
  switch (act.kind) {
    case "tag":
      if (name && !c.tags.some((t) => t.toLowerCase() === name.toLowerCase())) c.tags.push(name);
      break;
    case "untag":
      c.tags = c.tags.filter((t) => t.toLowerCase() !== name.toLowerCase());
      break;
    case "rate":
      c.rating = (act.rating as number | null) ?? null;
      break;
    case "add_to_collection":
      if (!c.cols.includes(Number(act.collection_id))) c.cols.push(Number(act.collection_id));
      break;
    case "new_collection": {
      const cid = mockCollections.length + 1;
      mockCollections.push({ collection_id: cid, name });
      c.cols.push(cid);
      break;
    }
    case "remove_from_collection":
      c.cols = c.cols.filter((x) => x !== Number(act.collection_id));
      break;
  }
  mockCuration.set(id, c);
  mockAudit += 1;
  return { audit_id: mockAudit, changed: 1 };
}

// ---- P11: sequences (browser preview only) ----
interface MockItem {
  item_id: number;
  clip_id: number;
  t0: number;
  t1: number;
  note: string | null;
}
const mockSequences: { sequence_id: number; title: string; items: MockItem[] }[] = [
  {
    sequence_id: 1,
    title: "Saturday recap",
    items: [
      { item_id: 1, clip_id: 1, t0: 2, t1: 7.5, note: "opening: the harbour" },
      { item_id: 2, clip_id: 2, t0: 0, t1: 4, note: null },
      { item_id: 3, clip_id: 3, t0: 1.25, t1: 6, note: "laughing at the table" },
    ],
  },
];
let mockItemId = 10;
const mockOutputs: Record<string, unknown>[] = [];

function mockSequenceView(id: number): unknown {
  const s = mockSequences.find((x) => x.sequence_id === id);
  if (!s) return null;
  const all = clips();
  let at = 0;
  const items = s.items.map((it, i) => {
    const c = all.find((x) => x.id === it.clip_id);
    const row = {
      ...it,
      position: i,
      clip_name: c?.originalName ?? `clip ${it.clip_id}`,
      local_date: c?.localDate ?? null,
      clip_duration_s: c?.durationS ?? null,
      record_in: at,
    };
    at += it.t1 - it.t0;
    return row;
  });
  return {
    info: mockSeqInfo(s),
    items,
    outputs: mockOutputs.filter((o) => o.sequence_id === id).reverse(),
  };
}

function mockSeqInfo(s: (typeof mockSequences)[number]) {
  return {
    sequence_id: s.sequence_id,
    title: s.title,
    note: null,
    items: s.items.length,
    duration_s: s.items.reduce((a, i) => a + i.t1 - i.t0, 0),
    created_at: 0,
    updated_at: 0,
  };
}

function mockSequenceAct(a: Record<string, unknown>): unknown {
  const act = a.action as Record<string, unknown>;
  const s = mockSequences.find((x) => x.sequence_id === Number(act.sequence_id));
  let created: number | null = null;
  switch (act.kind) {
    case "create":
      created = mockSequences.length + 1;
      mockSequences.push({ sequence_id: created, title: String(act.title), items: [] });
      break;
    case "add_many":
      for (const id of (act.clip_ids as number[]) ?? []) {
        const c = clips().find((x) => x.id === id);
        s?.items.push({
          item_id: ++mockItemId,
          clip_id: id,
          t0: 0,
          t1: c?.durationS ?? 5,
          note: null,
        });
      }
      break;
    case "add": {
      const c = clips().find((x) => x.id === Number(act.clip_id));
      s?.items.push({
        item_id: ++mockItemId,
        clip_id: Number(act.clip_id),
        t0: Number(act.t0 ?? 0),
        t1: Number(act.t1 ?? c?.durationS ?? 5),
        note: null,
      });
      break;
    }
    case "remove":
      if (s) s.items = s.items.filter((i) => i.item_id !== Number(act.item_id));
      break;
    case "move":
      if (s) {
        const i = s.items.findIndex((x) => x.item_id === Number(act.item_id));
        const [it] = s.items.splice(i, 1);
        if (it) s.items.splice(Number(act.to), 0, it);
      }
      break;
    case "trim":
      for (const q of mockSequences)
        for (const it of q.items)
          if (it.item_id === Number(act.item_id)) {
            it.t0 = Number(act.t0 ?? it.t0);
            it.t1 = Number(act.t1 ?? it.t1);
          }
      break;
  }
  mockAudit += 1;
  return { audit_id: mockAudit, changed: 1, sequence_id: created };
}

function mockSequenceOutput(a: Record<string, unknown>): unknown {
  const r = a.request as Record<string, unknown>;
  const id = mockOutputs.length + 1;
  const kind = r.kind === "export" ? String(r.format) : String(r.kind);
  const ext = kind === "render" ? "mp4" : kind === "resolve" ? "fcpxml" : kind;
  const o: Record<string, unknown> = {
    output_id: id,
    sequence_id: Number(r.sequence_id),
    kind,
    state: "running",
    progress: 0,
    path: null,
    detail: null,
    error: null,
    started_at: Date.now(),
    finished_at: null,
  };
  mockOutputs.push(o);
  window.setTimeout(() => {
    o.state = "done";
    o.progress = 1;
    o.path = `C:\\Users\\you\\DailiesLibrary\\exports\\Saturday recap.${ext}`;
  }, 1500);
  return id;
}

function mockPeopleInvoke(cmd: string, a: Record<string, unknown>): unknown {
  switch (cmd) {
    case "sequences_list":
      return mockSequences.map(mockSeqInfo);
    case "sequence_view":
      return mockSequenceView(Number(a.id));
    case "sequence_act":
      return mockSequenceAct(a);
    case "sequence_output":
      return mockSequenceOutput(a);
    case "edit_output":
      return mockOutputs.find((o) => o.output_id === Number(a.id)) ?? null;
    case "export_dir":
      return "C:\\Users\\you\\DailiesLibrary\\exports";
    case "reveal_output":
      return null;
    case "clip_curation":
      return mockCurationView(Number(a.id));
    case "curate":
      return mockCurate(a);
    case "undo_change": {
      const f = mockUndo.get(Number(a.auditId));
      mockUndo.delete(Number(a.auditId));
      f?.();
      mockAudit += 1;
      return 1;
    }
    case "people_overview":
      return mockOverview();
    case "person_page":
      return mockPerson(Number(a.id));
    case "face_cluster": {
      const g = mockOverview().face_clusters.find((x) => x.cluster_id === Number(a.id));
      return g?.faces ?? [];
    }
    case "voice_cluster":
      return [];
    case "people_action":
      mockAudit += 1;
      return { audit_id: mockAudit, person_id: null, tracks_changed: 3 };
    case "people_history":
      return mockHistory;
    case "forget_person":
      return {
        person_id: Number(a.id),
        face_refs: 12,
        voice_refs: 4,
        face_tracks: 40,
        speaker_tracks: 9,
        thumbs_deleted: 40,
      };
    case "faces_available":
      return true;
    default:
      return undefined;
  }
}

/** Who is in a synthetic clip (detail panel). */
function mockCast(c: LibraryClip): ClipPerson[] {
  const dur = c.durationS ?? 10;
  return c.people
    .filter((p) => p.name)
    .map((p) => ({
      person_id: p.id,
      name: p.name,
      face_cluster_id: null,
      source: (p.id === 1 ? "seen + heard" : "seen") as Source,
      ranges: [
        { t0: 0, t1: Math.min(dur, 5), source: "seen" as const },
        ...(p.id === 1 ? [{ t0: 2, t1: Math.min(dur, 4), source: "heard" as const }] : []),
      ],
      face: mockFace(p.id * 10, c.id, p.id),
      is_operator: false,
    }));
}

// ---- Deleting clips (browser preview): a deleted set, so delete → Recently deleted →
// restore round-trips. Clips not backed up (and every fourth one, so the typed confirmation
// can be seen) count as having no verified backup copy; `?backupCheckFail` shows the
// "backup couldn't be checked" state. ----
const mockDeleted = new Map<number, { at: number; state: "trash" | "purged" }>();
/** Undo of the preview's delete / restore, by audit id. */
const mockUndo = new Map<number, () => void>();

function mockBackedUp(c: LibraryClip): boolean {
  return c.backup === "backed_up" && c.id % 4 !== 0;
}
const mockClipBytes = (c: LibraryClip) => Math.round((c.durationS ?? 10) * 12.5e6);

function mockDeletePlan(ids: number[], purge: boolean): DeletePlan {
  const all = new Map(clips().map((c) => [c.id, c]));
  const list = ids.map((id) => all.get(id)).filter((c): c is LibraryClip => !!c);
  const fail = new URLSearchParams(window.location.search).has("backupCheckFail");
  const unbacked = purge ? list.filter((c) => fail || !mockBackedUp(c)).map((c) => c.id) : [];
  return {
    purge,
    clips: list.map((c) => ({
      id: c.id,
      originalName: c.originalName,
      localDate: c.localDate,
      startUtc: c.startUtc,
      durationS: c.durationS,
      state: mockDeleted.get(c.id)?.state ?? "live",
      backedUp: !fail && mockBackedUp(c),
      originalState: (c.originalState as "present" | "evicted" | null) ?? null,
      localBytes: c.originalState === "evicted" ? 0 : mockClipBytes(c),
    })),
    backupConnected: true,
    checkedRemote: purge && !fail,
    remoteError: purge && fail ? "Google Drive didn't answer in time" : null,
    unbacked,
    confirmPhrase: purge && unbacked.length > 0 ? `delete ${list.length} clips` : null,
    freesBytes: purge
      ? list.reduce((n, c) => n + (c.originalState === "evicted" ? 0 : mockClipBytes(c)), 0)
      : 0,
  };
}

function mockDeleteClips(ids: number[], purge: boolean, typed: string | null): unknown {
  // Like the service: check again at delete time.
  const plan = mockDeletePlan(ids, purge);
  if (plan.confirmPhrase && (typed ?? "").trim().toLowerCase() !== plan.confirmPhrase) {
    throw new Error(
      `${plan.unbacked.length} of these clips have no backup copy: type “${plan.confirmPhrase}” to delete their footage.`,
    );
  }
  const now = Date.now();
  const skipped: { clipId: number; reason: string }[] = [];
  const done: number[] = [];
  for (const id of ids) {
    const prev = mockDeleted.get(id);
    if (purge && prev?.state === "purged") {
      skipped.push({ clipId: id, reason: "its footage is already deleted" });
      continue;
    }
    if (!purge && prev) {
      skipped.push({ clipId: id, reason: "already in Recently deleted" });
      continue;
    }
    mockDeleted.set(id, { at: prev?.at ?? now, state: purge ? "purged" : "trash" });
    done.push(id);
  }
  mockAudit += 1;
  if (!purge) mockUndo.set(mockAudit, () => done.forEach((id) => mockDeleted.delete(id)));
  return {
    auditId: purge ? null : mockAudit,
    deleted: purge ? [] : done,
    purged: purge ? done : [],
    skipped,
    freedBytes: purge ? plan.freesBytes : 0,
  };
}

function mockDeletedClips(): DeletedClip[] {
  const all = new Map(clips().map((c) => [c.id, c]));
  return [...mockDeleted]
    .sort((x, y) => y[1].at - x[1].at)
    .flatMap(([id, d]) => {
      const c = all.get(id);
      if (!c) return [];
      const purged = d.state === "purged";
      return [
        {
          ...c,
          thumbs: purged ? null : c.thumbs,
          playable: purged ? ("none" as const) : c.playable,
          deletedAt: d.at,
          deletedState: d.state,
          backedUp: mockBackedUp(c),
          restorable: !purged || mockBackedUp(c),
          restoreNeedsDownload: purged,
          downloadBytes: purged ? mockClipBytes(c) : 0,
        },
      ];
    });
}

async function mockRestore(ids: number[]): Promise<unknown> {
  const all = new Map(clips().map((c) => [c.id, c]));
  const restored: number[] = [];
  const fromBackup: number[] = [];
  const failed: { clipId: number; reason: string }[] = [];
  for (const id of ids) {
    const d = mockDeleted.get(id);
    const c = all.get(id);
    if (!d || !c) failed.push({ clipId: id, reason: "not deleted" });
    else if (d.state === "trash") restored.push(id);
    else if (mockBackedUp(c)) fromBackup.push(id);
    else failed.push({ clipId: id, reason: "no backup copy" });
  }
  // Downloads from the backup: a few progress events, like the service's rehydrate.
  for (let step = 1; step <= 5 && fromBackup.length; step++) {
    await new Promise((r) => window.setTimeout(r, 300));
    for (const id of fromBackup) {
      const c = all.get(id)!;
      const total = mockClipBytes(c);
      mockEmit("backup-event", {
        type: "rehydrateProgress",
        clipId: id,
        fileId: id * 10,
        path: c.originalName,
        bytes: Math.round((total * step) / 5),
        total,
      });
    }
  }
  const was = new Map(restored.map((id) => [id, mockDeleted.get(id)!]));
  [...restored, ...fromBackup].forEach((id) => mockDeleted.delete(id));
  mockAudit += 1;
  // Undo puts the one-click restores back in Recently deleted.
  mockUndo.set(mockAudit, () => restored.forEach((id) => mockDeleted.set(id, was.get(id)!)));
  return { auditId: restored.length ? mockAudit : null, restored, fromBackup, failed };
}

/** Import in the preview: nothing new on the "card", but the deleted clips are on it and
 * are skipped (or, with "Import anyway", brought back). */
function mockImport(path: string, includeDeleted: boolean) {
  const ids = [...mockDeleted.keys()];
  window.setTimeout(() => {
    mockEmit("ingest-event", {
      type: "started",
      ingestId: 1,
      root: path,
      clipsTotal: ids.length,
      filesTotal: 0,
      bytesToCopy: 0,
    });
    if (includeDeleted) ids.forEach((id) => mockDeleted.delete(id));
    mockEmit("ingest-event", {
      type: "finished",
      ingestId: 1,
      summary: {
        clipsNew: 0,
        filesCopied: 0,
        root: path,
        clipsDeletedSkipped: includeDeleted ? 0 : ids.length,
        deletedSkippedIds: includeDeleted ? [] : ids,
        clipsUndeleted: includeDeleted ? ids.length : 0,
      },
    });
  }, 200);
}
