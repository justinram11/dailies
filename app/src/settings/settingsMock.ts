// Browser-preview answers for the Settings page and the first-run wizard (no Tauri).
// `?wizard` in the URL shows the wizard; `?backup=off` is a setup without a backup.
import type {
  DownloadState,
  ModelFileView,
  ModelGroup,
  ModelsView,
  SetupState,
  StageInfo,
} from "./settingsApi";

const GB = 1e9;
const MB = 1e6;

const groups: ModelGroup[] = [
  {
    id: "speech",
    label: "Speech to text",
    enables: "Transcripts and search by what was said (Whisper large-v3-turbo + Silero VAD)",
    recommended: true,
    licence: "MIT",
    note: null,
  },
  {
    id: "speakers",
    label: "Speakers",
    enables: "Who spoke when, and voices recognised across clips (needs Speech)",
    recommended: true,
    licence: "MIT, Apache-2.0",
    note: null,
  },
  {
    id: "faces",
    label: "Faces",
    enables: "Face groups and people (InsightFace SCRFD + ArcFace)",
    recommended: true,
    licence: "InsightFace buffalo_l: non-commercial research use only",
    note: "These face models are licensed for non-commercial use only: fine for your own library, not for redistribution.",
  },
  {
    id: "visual",
    label: "Visual search",
    enables: "Search by what is visible (SigLIP 2)",
    recommended: true,
    licence: "Apache-2.0",
    note: null,
  },
  {
    id: "text",
    label: "Meaning search",
    enables: "Search captions and transcripts by meaning (Qwen3-Embedding 0.6B)",
    recommended: true,
    licence: "Apache-2.0",
    note: null,
  },
  {
    id: "vlm",
    label: "Scene captions and day summaries",
    enables: "Scene descriptions, events and day summaries (Qwen3.6-35B-A3B)",
    recommended: false,
    licence: "Apache-2.0",
    note: "Large: 21 GB download, needs a GPU with ~24 GB of memory available.",
  },
];

const files: [string, string, string, number][] = [
  ["whisper", "speech", "whisper/ggml-large-v3-turbo.bin", 1.62 * GB],
  ["vad", "speech", "sherpa/silero_vad.onnx", 0.64 * MB],
  ["segmentation", "speakers", "sherpa/…/model.onnx", 6 * MB],
  ["speaker-embedding", "speakers", "sherpa/3dspeaker….onnx", 39.6 * MB],
  ["face-detector", "faces", "insightface/buffalo_l/det_10g.onnx", 16.9 * MB],
  ["face-recognizer", "faces", "insightface/buffalo_l/w600k_r50.onnx", 174 * MB],
  ["siglip-vision", "visual", "siglip2-base-patch16-224/onnx/vision_model.onnx", 372 * MB],
  ["siglip-text", "visual", "siglip2-base-patch16-224/onnx/text_model.onnx", 1.13 * GB],
  ["siglip-tokenizer", "visual", "siglip2-base-patch16-224/tokenizer.json", 34 * MB],
  ["text-embedding", "text", "embed/Qwen3-Embedding-0.6B-Q8_0.gguf", 639 * MB],
  ["vlm", "vlm", "vlm/Qwen3.6-35B-A3B/Qwen3.6-35B-A3B-Q4_K_M.gguf", 20.54 * GB],
  ["vlm-projector", "vlm", "vlm/Qwen3.6-35B-A3B/mmproj-Q8_0.gguf", 614 * MB],
];

const present = new Set<string>(["vad", "segmentation", "speaker-embedding"]);
let setupDone = false;
let cardCleanup = false;

// ---- Events in the browser preview: a tiny bus behind `mockListen`, and a simulated
// model download (queued → downloading → done; pause keeps the partial file) so the
// progress, pause and resume states can be looked at without the service. ----
type Listener = (e: { payload: unknown }) => void;
const listeners = new Map<string, Set<Listener>>();

export function mockSubscribe(event: string, cb: Listener): () => void {
  const set = listeners.get(event) ?? new Set<Listener>();
  listeners.set(event, set);
  set.add(cb);
  return () => set.delete(cb);
}

export function mockEmit(event: string, payload: unknown) {
  listeners.get(event)?.forEach((cb) => cb({ payload }));
}

const partial = new Map<string, number>([["whisper", 0.4 * GB]]);
const states = new Map<string, DownloadState>();
let queue: string[] = [];
let timer: ReturnType<typeof setInterval> | null = null;
/** Simulated link: 55 MB/s, so the recommended set takes about a minute. */
const TICK_MS = 250;
const TICK_BYTES = 13.75 * MB;

function sizeOf(id: string): number {
  return files.find((f) => f[0] === id)?.[3] ?? 0;
}

function progress(id: string, state: DownloadState) {
  states.set(id, state);
  mockEmit("model-event", { type: "progress", id, state });
}

function stopDownloads() {
  if (timer) clearInterval(timer);
  timer = null;
  queue = [];
  mockEmit("model-event", { type: "idle" });
}

function startDownloads(ids: string[]) {
  queue = ids.filter((id) => !present.has(id));
  for (const id of queue)
    progress(id, { state: "queued", done: partial.get(id) ?? 0, total: sizeOf(id), error: null });
  if (timer) clearInterval(timer);
  timer = setInterval(() => {
    const id = queue[0];
    if (!id) return stopDownloads();
    const total = sizeOf(id);
    const done = Math.min(total, (partial.get(id) ?? 0) + TICK_BYTES);
    partial.set(id, done);
    if (done >= total) {
      present.add(id);
      partial.delete(id);
      queue.shift();
      progress(id, { state: "done", done: total, total, error: null });
    } else {
      progress(id, { state: "downloading", done, total, error: null });
    }
  }, TICK_MS);
}

function modelsView(): ModelsView {
  return {
    dir: "C:\\Users\\you\\DailiesLibrary\\models",
    groups,
    busy: timer != null,
    freeBytes: 412 * GB,
    files: files.map(([id, group, path, bytes]): ModelFileView => ({
      id,
      group,
      path,
      bytes,
      downloadBytes: bytes,
      present: present.has(id),
      partialBytes: partial.get(id) ?? 0,
      source: "Hugging Face (pinned revision)",
      download: states.get(id) ?? null,
    })),
  };
}

function setupState(): SetupState {
  const params = new URLSearchParams(window.location.search);
  return {
    showWizard: params.has("wizard") && !setupDone,
    setupDone,
    clips: 2000,
    libraryRoot: "C:\\Users\\you\\DailiesLibrary",
    defaultLibraryRoot: "C:\\Users\\you\\DailiesLibrary",
    configDir: "C:\\Users\\you\\AppData\\Roaming\\Dailies",
    modelsDir: "C:\\Users\\you\\DailiesLibrary\\models",
    logsDir: "C:\\Users\\you\\DailiesLibrary\\logs",
    luts: 2,
    profilesWithLut: ["dlog", "dlog2"],
    backupConfigured: params.get("backup") !== "off",
    offerCardCleanup: cardCleanup,
  };
}

const stages: StageInfo[] = [
  ["telemetry", "Camera telemetry (ISO, shutter, gimbal)", false, []],
  ["proxy", "Proxies for playback", false, ["thumbs", "segment", "keyframes"]],
  ["thumbs", "Thumbnails", true, []],
  ["audio", "Kept audio and mic setup", false, ["transcribe", "diarize"]],
  ["transcribe", "Transcripts (Whisper)", true, ["diarize", "voices", "caption", "embed", "day"]],
  ["diarize", "Speakers within a clip", true, ["voices", "people"]],
  ["faces", "Faces (detect and embed)", true, ["people"]],
  ["caption", "Scene captions (VLM)", true, ["embed", "day"]],
  ["embed", "Search vectors", true, ["day"]],
  ["day", "Events and day summaries", true, []],
].map(([stage, label, reprocessable, dependents]) => ({
  stage: stage as string,
  label: label as string,
  reprocessable: reprocessable as boolean,
  dependents: dependents as string[],
  version: `${stage as string}-v1`,
  generation: 0,
  current: stage === "caption" ? 1840 : 2000,
  outdated: 0,
  queued: stage === "caption" ? 160 : 0,
  running: stage === "caption" ? 1 : 0,
  failed: 0,
}));

export function mockSettingsInvoke(cmd: string, a: Record<string, unknown>): unknown {
  switch (cmd) {
    case "setup_state":
      return setupState();
    case "setup_finish":
      setupDone = true;
      return null;
    case "set_library_root":
      return a.path;
    case "restart_service_cmd":
      return null;
    case "import_luts":
      return { imported: ["DJI_D-Log_to_Rec.709_V2.0.cube"], already: [], skipped: [] };
    case "models_view":
      return modelsView();
    case "models_download":
      startDownloads((a.ids as string[]) ?? []);
      return ((a.ids as string[]) ?? []).length;
    case "models_cancel":
      for (const id of queue)
        progress(id, {
          state: "cancelled",
          done: partial.get(id) ?? 0,
          total: sizeOf(id),
          error: null,
        });
      stopDownloads();
      return null;
    case "reprocess_stages":
      return stages;
    case "reprocess_stage":
      return {
        stage: a.stage,
        generation: 1,
        version: `${String(a.stage)}-v1+r1`,
        jobsCreated: 2000,
        staleJobsDropped: 0,
        dependents: stages.find((s) => s.stage === a.stage)?.dependents ?? [],
      };
    case "integrity_last":
      return null;
    case "integrity_check":
      return {
        startedAt: Date.now(),
        elapsedS: a.full ? 312.4 : 1.8,
        full: a.full === true,
        dbCheck: ["ok"],
        vectorsCheck: ["ok"],
        foreignKeyViolations: 0,
        filesChecked: 8123,
        bytesHashed: a.full ? 1.92e12 : 0,
        cardFileIssues: [],
        derivedMissing: [],
        orphans: ["originals/2026/2026-11-24/STRAY.MP4"],
        orphanBytes: 1.2e9,
        ok: true,
      };
    case "export_diagnostics":
      return {
        path: "C:\\Users\\you\\Downloads\\dailies-diagnostics-20261125T230000Z.zip",
        bytes: 812_000,
        entries: ["config/config.toml", "logs/dailies.2026-11-25.log", "versions.json"],
      };
    case "open_folder":
    case "reveal_file":
      return null;
    case "app_info":
      return {
        version: "mock",
        os: "windows",
        arch: "x86_64",
        sidecars: [
          { name: "ffmpeg", version: "9.0.2", path: "sidecars\\ffmpeg.exe", error: null },
          { name: "rclone", version: "1.76.0", path: "sidecars\\rclone.exe", error: null },
          { name: "whisper-server", version: null, path: null, error: "whisper-server not found" },
        ],
      };
    case "card_cleanup_setting":
      if (typeof a.enable === "boolean") cardCleanup = a.enable;
      return cardCleanup;
    case "card_cleanup_cards":
      return [
        {
          cardId: 1,
          label: "Pocket4P",
          serial: "31E1D9D7",
          lastRoot: "F:\\",
          clips: 21,
          mounted: true,
        },
      ];
    case "card_cleanup_check":
      return {
        ok: true,
        confirmToken: "mock-token",
        confirmText: "Pocket4P",
        expiresAt: Date.now() + 600_000,
        plan: {
          cardId: 1,
          root: a.root,
          label: "Pocket4P",
          clips: 21,
          files: Array.from({ length: 85 }, (_, i) => ({
            fileId: i + 1,
            clipId: Math.floor(i / 4) + 1,
            role: i % 4 === 0 ? "original" : "lrf",
            cardPath: `DCIM/DJI_001/DJI_${String(i + 1).padStart(4, "0")}.MP4`,
            libraryPath: `originals/2026/2026-11-24/DJI_${String(i + 1).padStart(4, "0")}.MP4`,
            size: Math.round(2.9e9 / 85),
          })),
          bytes: 2.9e9,
          blockers: [],
          leftAlone: 6,
        },
      };
    case "card_cleanup_clear":
      if (a.typed !== "Pocket4P") throw new Error("type the card's name exactly (Pocket4P)");
      return { deleted: 85, bytes: 2.9e9, skipped: [] };
    default:
      return undefined;
  }
}
