import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen as tauriListen, type UnlistenFn } from "@tauri-apps/api/event";
import { mockInvoke, mockListen, mockMediaUrl } from "./mock";

/** True inside the Tauri webview; false in a plain browser (Vite dev server), where the
 * UI runs against synthetic data from `mock.ts` (layout work, grid performance). */
export const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  return inTauri ? tauriInvoke<T>(cmd, args) : mockInvoke<T>(cmd, args);
}

export function listen<T>(event: string, cb: (e: { payload: T }) => void): Promise<UnlistenFn> {
  return inTauri ? tauriListen<T>(event, cb) : mockListen<T>(event, cb);
}

export interface QueueCounts {
  queued: number;
  running: number;
  done: number;
  failed: number;
}

export interface Status {
  version: string;
  baseUrl: string;
  library: string;
  paused: boolean;
  running: number;
  jobs: QueueCounts;
  demoEnabled: boolean;
}

export interface MediaAccess {
  baseUrl: string;
  token: string;
  selftest: string | null;
  selftestViewer: boolean;
  selftestDemo: boolean;
}

export interface JobRow {
  id: number;
  clipId: number;
  kind: string;
  state: string;
  priority: number;
  attempts: number;
  lastError: string | null;
  progress: number | null;
  pipelineVersion: string;
  createdAt: number;
  startedAt: number | null;
  finishedAt: number | null;
}

export interface JobEvent {
  jobId: number;
  clipId: number;
  kind: string;
  state: string;
  attempt: number;
  progress: number | null;
  error: string | null;
}

export interface ClipRow {
  id: number;
  originalName: string;
  cardId: number | null;
  cameraModel: string | null;
  startUtc: number | null;
  tzOffsetMin: number | null;
  localDate: string | null;
  timeSource: string;
  timeFlag: string | null;
  durationS: number | null;
  fps: number | null;
  captureFps: number | null;
  slowmoFactor: number | null;
  width: number | null;
  height: number | null;
  colorProfile: string;
  colorProfileSource: string;
  colorProfileRaw: string | null;
  iso: number | null;
  shutter: string | null;
  wb: number | null;
  files: number;
  bytes: number;
}

/** Ingest progress (Rust `IngestEvent`, tagged by `type`). */
export type IngestEvent =
  | { type: "requested"; root: string; label: string | null; profile: string }
  | {
      type: "started";
      ingestId: number;
      root: string;
      clipsTotal: number;
      filesTotal: number;
      bytesToCopy: number;
    }
  | {
      type: "progress";
      ingestId: number;
      filesDone: number;
      filesTotal: number;
      /** Recordings copied and verified, of the `clipsTotal` that need copying. */
      clipsDone?: number;
      clipsTotal?: number;
      bytesDone: number;
      bytesToCopy: number;
      current: string;
      /** `copying` or `verifying` (re-reading the copy of `current`). */
      phase?: "copying" | "verifying";
      /** Since the copy started: speed and time left. */
      elapsedMs?: number;
    }
  | { type: "pausedForSpace"; ingestId: number; message: string }
  | { type: "finished"; ingestId: number; summary: IngestSummary }
  | { type: "failed"; ingestId: number; error: string }
  /** After `finished`: the new clips' jobs still to run (sent when the count changes). */
  | {
      type: "processing";
      ingestId: number;
      clips: number;
      jobsPending: number;
      jobsFailed: number;
    }
  | { type: "ready"; ingestId: number; clips: number; days: string[]; failedJobs?: number };

/** The end of an import (`finished.summary`). */
export interface IngestSummary {
  clipsNew: number;
  filesCopied: number;
  /** Recordings already in the library (skipped without copying). */
  clipsExisting?: number;
  /** "Pocket 4 Pro", "Phone". */
  sourceName?: string;
  /** The folder or card that was imported. */
  root?: string;
  /** Clips on the card that were deleted from the library before: not imported again. */
  clipsDeletedSkipped?: number;
  deletedSkippedIds?: number[];
  /** Deleted clips brought back by "Import anyway" (`includeDeleted`). */
  clipsUndeleted?: number;
}

export interface BackupCounts {
  filesTotal: number;
  filesVerified: number;
  filesPending: number;
  filesFailing: number;
  bytesTotal: number;
  bytesPending: number;
  clipsTotal: number;
  clipsBackedUp: number;
}

export interface BackupAlert {
  kind: string;
  message: string;
  firstAt: number;
  lastAt: number;
}

export interface BackupStatus {
  configured: boolean;
  remote: string;
  remoteType: string;
  clientId: string;
  scope: string;
  running: boolean;
  counts: BackupCounts;
  etaS: number | null;
  speedBps: number | null;
  lastCycleAt: number | null;
  lastSnapshot: string | null;
  lastSnapshotAt: number | null;
  lastError: string | null;
  alerts: BackupAlert[];
  /** P9-T4/T6: free space, threshold, eviction on/off, what would be evicted next. */
  storage: StoragePlan | null;
  lastEviction: EvictReport | null;
  lastEvictionAt: number | null;
  storageLog: StorageLogRow[];
}

export interface PlanClip {
  clipId: number;
  name: string;
  localDate: string | null;
  startUtc: number | null;
  bytes: number;
  files: number;
}

export interface StoragePlan {
  enabled: boolean;
  freeBytes: number;
  totalBytes: number;
  thresholdBytes: number;
  minFreePercent: number;
  minFreeBytes: number;
  belowThreshold: boolean;
  evictableClips: number;
  evictableBytes: number;
  wouldEvict: PlanClip[];
  wouldFreeBytes: number;
  next: PlanClip[];
  blocked: {
    pinned: number;
    starred: number;
    inCollection: number;
    pendingJobs: number;
    notBackedUp: number;
    outputsNotCurrent: number;
    recentlyDownloaded: number;
  };
  evictedClips: number;
  evictedBytes: number;
}

export interface EvictReport {
  freeBefore: number;
  targetFree: number;
  freedBytes: number;
  evicted: number[];
  refused: [number, string][];
  skipped: [number, string][];
  requeued: string[];
  aborted: string | null;
}

export interface StorageLogRow {
  at: number;
  action: "evict" | "rehydrate";
  clipId: number | null;
  path: string;
  size: number;
}

export interface EvictionChange {
  enabled: boolean;
  /** False: only a preview (turning on needs a confirmation). */
  applied: boolean;
  plan: StoragePlan;
}

export interface RehydrateReport {
  clips: number[];
  filesDownloaded: number;
  bytesDownloaded: number;
  alreadyLocal: number[];
  failures: string[];
}

/** Backup events the UI uses (the rest only trigger a refresh). */
export type BackupEvent =
  | {
      type: "rehydrateProgress";
      clipId: number;
      fileId: number;
      path: string;
      bytes: number;
      total: number;
    }
  | { type: "clipRehydrated"; clipId: number; bytes: number }
  | { type: "rehydrateFailed"; clipId: number; error: string }
  | { type: "clipEvicted"; clipId: number; bytes: number }
  | { type: string };

export interface RestoreReport {
  snapshot: string;
  clips: number;
  filesKnown: number;
  filesInDrive: number;
  notInDrive: string[];
  unknownIngested: string[];
  originalsDownloaded: number;
  bytesDownloaded: number;
  originalsLeftInDrive: number;
  downloadFailures: string[];
  modelsToDownload: string[];
  derivedMissing: string[];
  regenerate: number;
  warnings: string[];
}

// ---- Phase 3: library, day timeline, viewer, detail ----

export type ColorProfile = "dlog" | "dlog2" | "hlg" | "rec709" | "unknown";
export type Look = "standard" | "vivid" | "off";

export interface ThumbInfo {
  tileW: number;
  tileH: number;
  cols: number;
  count: number;
  posterIndex: number;
  fps: number;
  /** Proxy frame index shown in each tile. */
  frames: number[];
  look: string;
  rev: string;
}

export interface PersonRef {
  id: number;
  name: string | null;
}

export interface LibraryClip {
  id: number;
  originalName: string;
  startUtc: number | null;
  tzOffsetMin: number | null;
  localDate: string | null;
  timeFlag: string | null;
  durationS: number | null;
  fps: number | null;
  slowmoFactor: number | null;
  width: number | null;
  height: number | null;
  colorProfile: ColorProfile;
  colorProfileSource: string;
  /** "proxy" | "lrf" (camera LRF, instant proxy) | "none" */
  playable: "proxy" | "lrf" | "none";
  proxyW: number | null;
  proxyH: number | null;
  proxyFps: number | null;
  /** Changes when the proxy is re-encoded; part of its URL (HTTP cache). */
  proxyRev: string | null;
  thumbs: ThumbInfo | null;
  backup: "backed_up" | "partial" | "pending" | "off";
  originalState: string | null;
  hasSpeech: boolean | null;
  people: PersonRef[];
  /** "Keep original on this computer" (never removed to free up space). */
  pinned: boolean;
}

export interface EventRow {
  id: number;
  title: string | null;
  summary: string | null;
  tStartUtc: number;
  tEndUtc: number;
}

export interface LineRow {
  clipId: number;
  t0: number;
  t1: number;
  text: string;
  speaker: string | null;
  /** speaker_tracks.id (null = no speaker assigned) */
  speakerId: number | null;
  /** Mic channel on two-mic clips (0 = left, 1 = right), else null. */
  channel: number | null;
  lowConf: boolean;
}

/** What the audio stage kept (P4-T1). */
export interface AudioRow {
  /** "mp4" | "aac" (slow motion) | "none" */
  source: string;
  /** "none" | "builtin" | "one_mic" | "two_mics" | "unknown" */
  setup: string;
  channels: number;
  /** "none" | "mix" | "left" | "right" | "both" */
  kept: string;
  durationS: number | null;
  /** Audio time × this = video time (the slow-mo factor for AAC audio). */
  timeScale: number;
}

export interface TranscriptRow {
  language: string | null;
  speechS: number;
  lines: number;
  words: number;
  dropped: number;
  model: string;
}

export interface SpeakerRow {
  id: number;
  label: string;
  person: string | null;
  personId: number | null;
  voiceClusterId: number | null;
  channel: number | null;
  speechS: number | null;
  turns: number;
  lines: number;
}

export interface SegmentRow {
  clipId: number;
  t0: number;
  t1: number;
  kind: string;
  caption: string | null;
  /** JSON array of tags (P5-T3). */
  tagsJson: string | null;
  /** Marked highlight-worthy by the VLM. */
  notable: boolean;
}

/** A notable scene picked for the day (P5-T5). */
export interface HighlightRow {
  clipId: number;
  t0: number;
  t1: number;
  caption: string | null;
}

export interface DayView {
  date: string;
  summary: string | null;
  clips: LibraryClip[];
  events: EventRow[];
  highlights: HighlightRow[];
  lines: LineRow[];
  segments: SegmentRow[];
}

export interface FileRow {
  id: number;
  role: string;
  name: string | null;
  path: string;
  size: number;
  localState: string;
  verified: boolean;
}

export interface ProxyRow {
  codec: string;
  width: number;
  height: number;
  fps: number;
  frames: number | null;
  hasAudio: boolean;
  tonemapped: boolean;
  encoder: string;
  encodeS: number | null;
}

export interface ClipDetail {
  clip: ClipRow;
  grid: LibraryClip | null;
  extra: {
    lens: string | null;
    audioSetup: string;
    serial: string | null;
    codec: string | null;
    bitDepth: number | null;
    /** "Keep original on this computer" (never evicted). */
    pinned: boolean;
  };
  proxy: ProxyRow | null;
  files: FileRow[];
  raw: unknown;
  segments: SegmentRow[];
  lines: LineRow[];
  people: PersonRef[];
  audio: AudioRow | null;
  transcript: TranscriptRow | null;
  speakers: SpeakerRow[];
  /** Phase 6: who is seen or heard, with time ranges, and unnamed faces. */
  cast: ClipPerson[];
}

export interface LutFile {
  name: string;
  hash: string;
  size: number;
  title: string | null;
}

export interface LooksView {
  luts: LutFile[];
  /** profile -> look -> LUT file name (null = none) */
  resolved: Record<string, Record<string, string | null>>;
  selected: Record<string, Look>;
  viewerRec709: boolean;
}

// ---- Phase 6: people (snake_case payloads, as the People API returns them) ----

/** A face shown in the UI: a face track's cover crop and where it is. */
export interface FaceRef {
  track_id: number;
  clip_id: number;
  /** The cover crop's time in the clip (seconds). */
  t: number;
  t0: number;
  t1: number;
  thumb: string | null;
  quality: number;
  max_w: number;
  /** "static" (a photo or poster) | "screen" (on a TV / in a frame) | null */
  suspect: string | null;
  person_id: number | null;
  /** "face" | "face_cluster" | "face_voice" | null */
  person_source: string | null;
  cluster_sim: number | null;
}

export type Source = "seen" | "heard" | "seen + heard";

export interface PersonCard {
  person_id: number;
  name: string | null;
  is_operator: boolean;
  cover: FaceRef | null;
  face_tracks: number;
  speaker_tracks: number;
  clips: number;
  seen_clips: number;
  heard_clips: number;
  first_date: string | null;
  last_date: string | null;
  source: Source | null;
}

export interface FaceGroup {
  cluster_id: number;
  tracks: number;
  clips: number;
  seen_s: number;
  first_utc: number | null;
  last_utc: number | null;
  person_id: number | null;
  person_name: string | null;
  ignored: boolean;
  hidden: boolean;
  assigned_tracks: number;
  suspect_tracks: number;
  faces: FaceRef[];
  /** Who the group's unnamed faces look most like (a question, never an assignment). */
  suggestion: { person_id: number; name: string | null; score: number; tracks: number } | null;
}

export interface VoiceGroup {
  cluster_id: number;
  embedding_model: string;
  tracks: number;
  clips: number;
  speech_s: number;
  first_utc: number | null;
  last_utc: number | null;
  person_id: number | null;
  person_name: string | null;
  is_operator: boolean;
  assigned_tracks: number;
  close_mic_share: number;
  sample: { clip_id: number; speaker_track_id: number; t0: number; t1: number } | null;
  operator: { clip_share: number; builtin_share: number; score: number };
}

export interface LinkQuestion {
  voice_cluster_id: number;
  face_cluster_id: number;
  /** "proposed" (confirm once) | "conflict" (a question) | "weak" */
  state: "proposed" | "conflict" | "weak";
  clips: number;
  strong_clips: number;
  mic_clips: number;
  lip_clips: number;
  cooccur_clips: number;
  face_person: { person_id: number; name: string | null } | null;
  voice_person: { person_id: number; name: string | null } | null;
  competing: number[];
  why: string;
  example_clip: number;
  example_t: number;
}

export interface PeopleOverview {
  people: PersonCard[];
  face_clusters: FaceGroup[];
  voice_clusters: VoiceGroup[];
  questions: LinkQuestion[];
  operator: {
    cluster_id: number;
    hint: { score: number; clip_share: number };
    runner_up: number | null;
  } | null;
  hidden_clusters: number;
  ignored_clusters: number;
  small_faces: number;
  unclustered_faces: number;
  notice: string;
}

export interface TimeRange {
  t0: number;
  t1: number;
  source: "seen" | "heard";
}

export interface Appearance {
  clip_id: number;
  clip_name: string;
  local_date: string | null;
  start_utc: number | null;
  tz_offset_min: number | null;
  duration_s: number | null;
  source: Source;
  ranges: TimeRange[];
  face: FaceRef | null;
}

export interface PersonPage {
  card: PersonCard;
  notes: string | null;
  faces: FaceRef[];
  face_clusters: number[];
  voice: {
    person_id: number;
    clusters: number[];
    tracks: number;
    clips: number;
    speech_s: number;
    refs: unknown[];
  };
  face_refs: number;
  appearances: Appearance[];
  often_with: { person_id: number; name: string | null; clips: number }[];
  maybe_faces: FaceRef[];
}

/** Someone seen or heard in a clip, or an unnamed face (detail panel). */
export interface ClipPerson {
  person_id: number | null;
  name: string | null;
  face_cluster_id: number | null;
  source: Source;
  ranges: TimeRange[];
  face: FaceRef | null;
  is_operator: boolean;
}

export interface VoiceMember {
  speaker_track_id: number;
  clip_id: number;
  clip_name: string;
  local_label: string;
  speech_s: number;
  person_id: number | null;
  start_utc: number | null;
}

/** People actions (each one undoable, except forgetting). */
export type PeopleAction =
  | { kind: "name_face_cluster"; cluster_id: number; person_id?: number; name?: string }
  | { kind: "name_voice_cluster"; cluster_id: number; person_id?: number; name?: string }
  // One face (`track_id`) or a multi-select (`track_ids`): one change, one undo.
  | {
      kind: "confirm_face";
      track_id?: number;
      track_ids?: number[];
      person_id?: number;
      name?: string;
    }
  | { kind: "reject_face"; track_id?: number; track_ids?: number[]; person_id: number }
  | { kind: "reject_voice"; track_id: number; person_id: number }
  | { kind: "merge_face_clusters"; keep: number; other: number }
  | { kind: "merge_voice_clusters"; keep: number; other: number }
  | { kind: "split_face_cluster"; cluster_id: number; track_ids: number[] }
  | { kind: "ignore_faces"; cluster_id?: number; track_ids?: number[]; ignored: boolean }
  | { kind: "hide_face_cluster"; cluster_id: number; hidden: boolean }
  | { kind: "confirm_link"; face_cluster_id: number; voice_cluster_id: number; name?: string }
  | { kind: "reject_link"; face_cluster_id: number; voice_cluster_id: number }
  | { kind: "rename_person"; person_id: number; name: string }
  | { kind: "merge_people"; keep: number; other: number }
  | { kind: "enrol_operator"; voice_cluster_id: number; name: string }
  | { kind: "undo"; audit_id: number };

export interface ActionOutcome {
  audit_id: number;
  person_id: number | null;
  tracks_changed: number;
}

export interface ActionRow {
  audit_id: number;
  at: number;
  actor: string;
  action: string;
  summary: string;
  undone: boolean;
  undoable: boolean;
}

export interface ForgetReport {
  person_id: number;
  face_refs: number;
  voice_refs: number;
  face_tracks: number;
  speaker_tracks: number;
  thumbs_deleted: number;
}

// ---- Phase 7: search ----

/** A recognised filter; `source` is the query text it came from (remove it to drop it). */
export interface SearchChip {
  kind: string;
  label: string;
  source: string;
}

export interface SnippetPart {
  text: string;
  /** Matched text (absent = false). */
  hit?: boolean;
}

export interface MomentClip {
  originalName: string;
  localDate: string | null;
  startUtc: number | null;
  tzOffsetMin: number | null;
  durationS: number | null;
  colorProfile: ColorProfile;
  slowmoFactor: number | null;
  width: number | null;
  height: number | null;
}

/** A search result: a time range in one clip (video seconds). */
export interface Moment {
  clipId: number;
  t0: number;
  t1: number;
  /** Where the viewer should start playing. */
  seek: number;
  timecode: string;
  atUtc: number | null;
  score: number;
  /** "transcript" | "caption" | "transcript_vec" | "caption_vec" | "image_vec" | "clip" | "person" */
  sources: string[];
  /** Why it matched: "said" (words or meaning of the speech), "seen" (the picture or the
   * caption's meaning), "caption" (the caption has the words). Empty for filter listings. */
  signals: string[];
  /** Each retriever's part: rank in its list (1 = best) and raw score. */
  matches: { source: string; rank: number; score: number }[];
  /** Matched only some of the words. */
  partial: boolean;
  lowConf: boolean;
  /** What was said (matched lines, or the surrounding transcript for a meaning match). */
  snippet: SnippetPart[];
  /** The scene caption, for "seen" / "caption" matches. */
  caption: SnippetPart[];
  speakers: string[];
  people: string[];
  clip: MomentClip;
}

export interface SearchResponse {
  query: { raw: string; chips: SearchChip[]; notes: string[] };
  moments: Moment[];
  total: number;
  offset: number;
  /** "text" | "filters" | "empty" */
  mode: string;
  retrievers: string[];
  rewritten: boolean;
  /** What the LLM made of the query, when it refined it. */
  rewrite?: { text: string; visual: string | null } | null;
  /** Query vectors used: "text", "image". */
  vectors?: string[];
  /** Models still loading (their results are missing this time). */
  warming?: string[];
  tookMs: number;
}

export interface ConnectDriveArgs {
  clientId: string | null;
  clientSecret: string | null;
  fullDriveScope?: boolean;
  confirmClientSwitch?: boolean;
}

export const api = {
  status: () => invoke<Status>("status"),
  mediaAccess: () => invoke<MediaAccess>("media_access"),
  listJobs: () => invoke<JobRow[]>("list_jobs"),
  listClips: () => invoke<ClipRow[]>("list_clips"),
  /** `includeDeleted`: also import clips that were deleted from the library before. */
  importFolder: (path: string, verifyFull = false, includeDeleted = false) =>
    invoke<void>("import_folder", { path, verifyFull, includeDeleted }),
  /** The latest import's events so far (replayed by the header's import indicator). */
  ingestRecent: () => invoke<IngestEvent[]>("ingest_recent"),
  onIngestEvent: (cb: (e: IngestEvent) => void): Promise<UnlistenFn> =>
    listen<IngestEvent>("ingest-event", (e) => cb(e.payload)),
  addDemoJob: () => invoke<number>("add_demo_job"),
  setPaused: (paused: boolean) => invoke<void>("set_paused", { paused }),
  retryJob: (id: number) => invoke<boolean>("retry_job", { id }),
  startOnLogin: (enable?: boolean) => invoke<boolean>("start_on_login", { enable }),
  backupStatus: () => invoke<BackupStatus>("backup_status"),
  backupConnectDrive: (a: ConnectDriveArgs) => invoke<unknown>("backup_connect_drive", { ...a }),
  backupConnectFolder: (path: string) => invoke<unknown>("backup_connect_folder", { path }),
  backupNow: () => invoke<void>("backup_now"),
  restoreFromBackup: (downloadOriginals = true) =>
    invoke<RestoreReport>("restore_from_backup", { downloadOriginals }),
  onBackupEvent: (cb: (e: BackupEvent) => void): Promise<UnlistenFn> =>
    listen<BackupEvent>("backup-event", (e) => cb(e.payload)),
  /** Turning on without `confirm` only previews; turning off is immediate. */
  setEviction: (enabled: boolean, confirm = false) =>
    invoke<EvictionChange>("storage_set_eviction", { enabled, confirm }),
  setEvictionThreshold: (minFreePercent: number, minFreeBytes: number) =>
    invoke<StoragePlan>("storage_set_threshold", { minFreePercent, minFreeBytes }),
  storageCheck: () => invoke<unknown>("storage_check"),
  downloadOriginals: (clips: number[]) => invoke<RehydrateReport>("download_originals", { clips }),
  setKeepLocal: (clips: number[], keep: boolean) =>
    invoke<number>("set_keep_local", { clips, keep }),
  onSigninUrl: (cb: (url: string) => void): Promise<UnlistenFn> =>
    listen<string>("backup-signin-url", (e) => cb(e.payload)),
  reportSelftest: (result: unknown, name?: string) =>
    invoke<void>("report_selftest", { result, name }),
  libraryClips: () => invoke<LibraryClip[]>("library_clips"),
  libraryClip: (id: number) => invoke<LibraryClip | null>("library_clip", { id }),
  dayView: (date: string) => invoke<DayView>("day_view", { date }),
  clipDetail: (id: number) => invoke<ClipDetail | null>("clip_detail", { id }),
  search: (query: string, limit = 50, offset = 0, rewrite = false) =>
    invoke<SearchResponse>("search", { query, limit, offset, rewrite }),
  /** Load the query models in the background (the search field got focus). */
  searchWarm: () => invoke<void>("search_warm"),
  looks: () => invoke<LooksView>("looks"),
  setLook: (a: { profile?: string; look?: Look; viewerRec709?: boolean }) =>
    invoke<number>("set_look", { ...a }),
  /** Returns the audit id (undo with `undoChange`). */
  setColorProfile: (id: number, profile: ColorProfile) =>
    invoke<number>("set_color_profile", { id, profile }),
  clipCuration: (id: number) => invoke<CurationView>("clip_curation", { id }),
  curate: (action: CurateAction) => invoke<CurateOutcome>("curate", { action }),
  /** Every tag and collection (suggestions for the multi-select's Tag / Add to collection). */
  curationLists: () => invoke<CurationLists>("curation_lists"),
  /** What deleting these clips would do; `purge` also deletes their footage here. */
  deletePlan: (clipIds: number[], purge: boolean) =>
    invoke<DeletePlan>("delete_plan", { clipIds, purge }),
  /** Soft delete (to Recently deleted, undoable) or, with `purge`, delete the footage on
   * this computer. Clips without a verified backup copy need `confirmUnbacked` = the plan's
   * `confirmPhrase` as typed. */
  deleteClips: (clipIds: number[], purge: boolean, confirmUnbacked: string | null = null) =>
    invoke<DeleteOutcome>("delete_clips", { clipIds, purge, confirmUnbacked }),
  /** Recently deleted, newest deletion first. */
  deletedClips: () => invoke<DeletedClip[]>("deleted_clips"),
  /** Back into the library; purged clips are downloaded from the backup first. */
  restoreClips: (clipIds: number[]) => invoke<RestoreOutcome>("restore_clips", { clipIds }),
  undoChange: (auditId: number) => invoke<number>("undo_change", { auditId }),
  sequences: () => invoke<SequenceInfo[]>("sequences_list"),
  sequenceView: (id: number) => invoke<SequenceView | null>("sequence_view", { id }),
  sequenceAct: (action: SequenceAction) => invoke<SequenceOutcome>("sequence_act", { action }),
  /** Start an export / render / Resolve hand-off; returns its output id. */
  sequenceOutput: (request: OutputRequest) => invoke<number>("sequence_output", { request }),
  editOutput: (id: number) => invoke<EditOutput | null>("edit_output", { id }),
  exportDir: () => invoke<string>("export_dir"),
  revealOutput: (path: string) => invoke<void>("reveal_output", { path }),
  revealOriginal: (id: number) => invoke<void>("reveal_original", { id }),
  openOriginal: (id: number) => invoke<void>("open_original", { id }),
  openInResolve: (id: number) => invoke<string>("open_in_resolve", { id }),
  reportCodecSupport: (hevc: boolean) => invoke<string>("report_codec_support", { hevc }),
  selftestReference: (clipId: number, frame: number, look: string) =>
    invoke<string>("selftest_reference", { clipId, frame, look }),
  selftestApplyLut: (clipId: number, look: string, width: number, height: number, rgb: string) =>
    invoke<string>("selftest_apply_lut", { clipId, look, width, height, rgb }),
  /** The service restarted (restore, setup finished, library folder changed): media
   * tokens and data are new. */
  onLibraryReplaced: (cb: () => void): Promise<UnlistenFn> =>
    listen<null>("library-replaced", () => cb()),
  onJobEvent: (cb: (e: JobEvent) => void): Promise<UnlistenFn> =>
    listen<JobEvent>("job-event", (e) => cb(e.payload)),
  peopleOverview: () => invoke<PeopleOverview>("people_overview"),
  personPage: (id: number) => invoke<PersonPage | null>("person_page", { id }),
  faceCluster: (id: number) => invoke<FaceRef[]>("face_cluster", { id }),
  voiceCluster: (id: number) => invoke<VoiceMember[]>("voice_cluster", { id }),
  peopleAction: (action: PeopleAction) => invoke<ActionOutcome>("people_action", { action }),
  peopleHistory: (limit = 30) => invoke<ActionRow[]>("people_history", { limit }),
  forgetPerson: (id: number, purge: boolean) =>
    invoke<ForgetReport>("forget_person", { id, purge }),
  facesAvailable: () => invoke<boolean>("faces_available"),
};

// ---- P8-T3: curation (snake_case payloads, like the People API) ----

export interface ClipCuration {
  rating: number | null;
  tags: string[];
  /** `[collection_id, name]`. */
  collections: [number, string][];
}
export interface TagInfo {
  tag_id: number;
  name: string;
  clips: number;
}
export interface CollectionInfo {
  collection_id: number;
  name: string;
  kind: string;
  items: number;
  created_at: number;
}
export interface CurationView {
  clip: ClipCuration;
  all_tags: TagInfo[];
  all_collections: CollectionInfo[];
}
export type CurateAction =
  | { kind: "tag"; clip_id: number; name: string }
  | { kind: "untag"; clip_id: number; name: string }
  | { kind: "rate"; clip_id: number; rating: number | null }
  | { kind: "add_to_collection"; clip_id: number; collection_id: number }
  | { kind: "new_collection"; clip_id: number; name: string }
  | { kind: "remove_from_collection"; clip_id: number; collection_id: number }
  // Multi-select: one change (one audit row, one undo) for every clip.
  | { kind: "tag_many"; clip_ids: number[]; names: string[] }
  | { kind: "rate_many"; clip_ids: number[]; rating: number | null }
  | { kind: "add_many_to_collection"; clip_ids: number[]; collection_id: number }
  | { kind: "new_collection_with"; clip_ids: number[]; name: string };
export interface CurationLists {
  all_tags: TagInfo[];
  all_collections: CollectionInfo[];
}
export interface CurateOutcome {
  audit_id: number;
  changed: number;
}

// ---- P11: sequences and outputs (snake_case payloads) ----

export interface SequenceInfo {
  sequence_id: number;
  title: string;
  note: string | null;
  items: number;
  duration_s: number;
  created_at: number;
  updated_at: number;
}
export interface SequenceItem {
  item_id: number;
  clip_id: number;
  position: number;
  t0: number;
  t1: number;
  note: string | null;
  clip_name: string;
  local_date: string | null;
  clip_duration_s: number | null;
  /** Where the item starts in the edit, seconds. */
  record_in: number;
}
export interface EditOutput {
  output_id: number;
  sequence_id: number | null;
  kind: "fcpxml" | "otio" | "edl" | "render" | "resolve";
  state: "running" | "done" | "failed";
  path: string | null;
  progress: number | null;
  detail: Record<string, unknown> | null;
  error: string | null;
  started_at: number;
  finished_at: number | null;
}
export interface SequenceView {
  info: SequenceInfo;
  items: SequenceItem[];
  outputs: EditOutput[];
}
export type SequenceAction =
  | { kind: "create"; title: string }
  | { kind: "rename"; sequence_id: number; title: string }
  | { kind: "add"; sequence_id: number; clip_id: number; t0?: number; t1?: number }
  /** Whole clips, appended in this order (one change). */
  | { kind: "add_many"; sequence_id: number; clip_ids: number[] }
  | { kind: "remove"; sequence_id: number; item_id: number }
  | { kind: "move"; sequence_id: number; item_id: number; to: number }
  | { kind: "trim"; item_id: number; t0?: number; t1?: number; note?: string };
export interface SequenceOutcome {
  audit_id: number;
  changed: number;
  sequence_id: number | null;
}
export type OutputRequest =
  | { kind: "export"; sequence_id: number; format: "fcpxml" | "otio" | "edl"; out_dir?: string }
  | {
      kind: "render";
      sequence_id: number;
      draft: boolean;
      out_dir?: string;
      crossfade_s?: number;
      captions: boolean;
      music?: string;
    }
  | { kind: "resolve"; sequence_id: number; color?: "lut" | "cst" | "none" };

// ---- Deleting clips (camelCase payloads) ----

export interface DeletePlanClip {
  id: number;
  originalName: string;
  localDate: string | null;
  startUtc: number | null;
  durationS: number | null;
  state: "live" | "trash" | "purged";
  backedUp: boolean;
  originalState: "present" | "evicted" | "missing" | null;
  localBytes: number;
}
export interface DeletePlan {
  purge: boolean;
  clips: DeletePlanClip[];
  backupConnected: boolean;
  checkedRemote: boolean;
  /** The backup couldn't be checked: its clips count as not backed up. */
  remoteError: string | null;
  /** Clip ids whose footage is not verified in the backup right now. */
  unbacked: number[];
  /** What must be typed to delete unbacked footage ("delete 3 clips"); only when `purge`
   * and some clips are unbacked. */
  confirmPhrase: string | null;
  freesBytes: number;
}
export interface DeleteOutcome {
  /** Undo id of a soft delete; null for a hard delete (not undoable). */
  auditId: number | null;
  /** Moved to Recently deleted. */
  deleted: number[];
  /** Footage deleted. */
  purged: number[];
  skipped: { clipId: number; reason: string }[];
  freedBytes: number;
}
export type DeletedClip = LibraryClip & {
  /** Unix ms. */
  deletedAt: number;
  /** "trash": files kept (one-click restore); "purged": footage deleted. */
  deletedState: "trash" | "purged";
  backedUp: boolean;
  restorable: boolean;
  restoreNeedsDownload: boolean;
  downloadBytes: number;
};
export interface RestoreOutcome {
  auditId: number | null;
  /** Back in the library. */
  restored: number[];
  /** Footage downloaded back from the backup; reprocessing queued. */
  fromBackup: number[];
  failed: { clipId: number; reason: string }[];
}

/** URL for a library media file. The token rides in the query string (D24). */
export function mediaUrl(access: MediaAccess, kind: string, name: string, rev?: string): string {
  if (!inTauri) return mockMediaUrl(kind, name);
  const v = rev ? `&v=${encodeURIComponent(rev)}` : "";
  return `${access.baseUrl}/media/${kind}/${encodeURIComponent(name)}?token=${access.token}${v}`;
}

/** What the viewer plays for a clip: the proxy, else the camera LRF (instant proxy). */
export function playUrl(access: MediaAccess, clip: LibraryClip): string | null {
  if (clip.playable === "proxy") {
    return mediaUrl(access, "proxies", `${clip.id}.mp4`, clip.proxyRev ?? undefined);
  }
  if (clip.playable === "lrf") return mediaUrl(access, "lrf", `${clip.id}.mp4`);
  return null;
}

/** The clip's thumbnail sprite, versioned so a re-render is fetched again. */
export function spriteUrl(access: MediaAccess, clip: LibraryClip): string | null {
  if (!clip.thumbs) return null;
  return mediaUrl(access, "thumbs", `${clip.id}.webp`, clip.thumbs.rev);
}

/** A face track's cover crop (P6). */
export function faceUrl(access: MediaAccess, face: FaceRef): string | null {
  if (!face.thumb) return null;
  return mediaUrl(access, "faces", `${face.track_id}.jpg`, face.thumb);
}

/** The kept 16 kHz audio of a clip (voice samples). */
export function audioUrl(access: MediaAccess, clipId: number): string {
  return mediaUrl(access, "audio", `${clipId}.flac`);
}
