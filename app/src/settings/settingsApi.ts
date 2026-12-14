// Settings page and first-run wizard (P10-T1, T3, T5, T6): the Tauri commands in
// app/src-tauri/src/settings.rs. Browser preview answers come from settingsMock.ts.
import type { UnlistenFn } from "@tauri-apps/api/event";
import { invoke, listen } from "../api";

export interface SetupState {
  showWizard: boolean;
  setupDone: boolean;
  clips: number;
  libraryRoot: string;
  defaultLibraryRoot: string;
  configDir: string;
  modelsDir: string;
  logsDir: string;
  luts: number;
  profilesWithLut: string[];
  backupConfigured: boolean;
  offerCardCleanup: boolean;
}

export interface ModelGroup {
  id: string;
  label: string;
  enables: string;
  recommended: boolean;
  licence: string;
  note: string | null;
}

export interface DownloadState {
  /** queued | downloading | verifying | done | failed | cancelled */
  state: string;
  done: number;
  total: number | null;
  error: string | null;
}

export interface ModelFileView {
  id: string;
  group: string;
  path: string;
  bytes: number;
  downloadBytes: number | null;
  present: boolean;
  partialBytes: number;
  source: string;
  download: DownloadState | null;
}

export interface ModelsView {
  dir: string;
  groups: ModelGroup[];
  files: ModelFileView[];
  busy: boolean;
  freeBytes: number | null;
}

export type ModelEvent = { type: "progress"; id: string; state: DownloadState } | { type: "idle" };

export interface LutImport {
  imported: string[];
  already: string[];
  skipped: [string, string][];
}

export interface StageInfo {
  stage: string;
  version: string;
  generation: number;
  current: number;
  outdated: number;
  queued: number;
  running: number;
  failed: number;
  reprocessable: boolean;
  label: string;
  dependents: string[];
}

export interface ReprocessReport {
  stage: string;
  generation: number;
  version: string;
  jobsCreated: number;
  staleJobsDropped: number;
  dependents: string[];
}

export interface FileIssue {
  fileId: number;
  clipId: number | null;
  role: string;
  path: string;
  problem: string;
}

export interface IntegrityReport {
  startedAt: number;
  elapsedS: number;
  full: boolean;
  dbCheck: string[];
  vectorsCheck: string[];
  foreignKeyViolations: number;
  filesChecked: number;
  bytesHashed: number;
  cardFileIssues: FileIssue[];
  derivedMissing: FileIssue[];
  orphans: string[];
  orphanBytes: number;
  ok: boolean;
}

export interface BundleReport {
  path: string;
  bytes: number;
  entries: string[];
}

export interface SidecarInfo {
  name: string;
  version: string | null;
  path: string | null;
  error: string | null;
}

export interface AppInfo {
  version: string;
  os: string;
  arch: string;
  sidecars: SidecarInfo[];
}

export interface KnownCard {
  cardId: number;
  label: string | null;
  serial: string | null;
  lastRoot: string | null;
  clips: number;
  mounted: boolean;
}

export interface CleanupFile {
  fileId: number;
  clipId: number | null;
  role: string;
  cardPath: string;
  libraryPath: string;
  size: number;
}

export interface CleanupPlan {
  cardId: number;
  root: string;
  label: string | null;
  clips: number;
  files: CleanupFile[];
  bytes: number;
  blockers: string[];
  leftAlone: number;
}

export interface CardCleanupOffer {
  plan: CleanupPlan;
  ok: boolean;
  confirmToken: string | null;
  confirmText: string;
  expiresAt: number | null;
}

export interface CleanupReport {
  deleted: number;
  bytes: number;
  skipped: string[];
}

export const settingsApi = {
  setupState: () => invoke<SetupState>("setup_state"),
  setupFinish: () => invoke<void>("setup_finish"),
  setLibraryRoot: (path: string) => invoke<string>("set_library_root", { path }),
  /** Restart the service (new models are picked up on start, D41). */
  restartService: () => invoke<void>("restart_service_cmd"),
  importLuts: (path: string) => invoke<LutImport>("import_luts", { path }),
  modelsView: () => invoke<ModelsView>("models_view"),
  modelsDownload: (ids: string[]) => invoke<number>("models_download", { ids }),
  modelsCancel: () => invoke<void>("models_cancel"),
  onModelEvent: (cb: (e: ModelEvent) => void): Promise<UnlistenFn> =>
    listen<ModelEvent>("model-event", (e) => cb(e.payload)),
  reprocessStages: () => invoke<StageInfo[]>("reprocess_stages"),
  reprocessStage: (stage: string) => invoke<ReprocessReport>("reprocess_stage", { stage }),
  integrityCheck: (full: boolean) => invoke<IntegrityReport>("integrity_check", { full }),
  integrityLast: () => invoke<IntegrityReport | null>("integrity_last"),
  onIntegrityProgress: (cb: (p: { done: number; total: number }) => void): Promise<UnlistenFn> =>
    listen<{ done: number; total: number }>("integrity-progress", (e) => cb(e.payload)),
  exportDiagnostics: () => invoke<BundleReport>("export_diagnostics"),
  openFolder: (which: "logs" | "library" | "models" | "luts" | "config" | "downloads") =>
    invoke<void>("open_folder", { which }),
  revealFile: (path: string) => invoke<void>("reveal_file", { path }),
  appInfo: () => invoke<AppInfo>("app_info"),
  cardCleanupSetting: (enable?: boolean) => invoke<boolean>("card_cleanup_setting", { enable }),
  cardCleanupCards: () => invoke<KnownCard[]>("card_cleanup_cards"),
  cardCleanupCheck: (root: string) => invoke<CardCleanupOffer>("card_cleanup_check", { root }),
  cardCleanupClear: (token: string, typed: string) =>
    invoke<CleanupReport>("card_cleanup_clear", { token, typed }),
};
