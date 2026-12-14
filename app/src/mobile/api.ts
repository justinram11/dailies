// The phone app's backend (P12-T4/T5): plain same-origin fetches to the phone listener
// (`/m/api`, `/m/media`), whose identity check rides on `tailscale serve` (D79), so no
// token. Shapes are the desktop's, so the desktop types are reused (types only: the
// desktop api.ts imports Tauri).
import type {
  ClipDetail,
  ColorProfile,
  DayView,
  LibraryClip,
  Look,
  LooksView,
  SearchResponse,
} from "../api";

export type { ClipDetail, ColorProfile, DayView, LibraryClip, Look, LooksView, SearchResponse };

export interface DayEntry {
  date: string;
  clips: number;
  durationS: number;
  summary: string | null;
  cover: LibraryClip | null;
}

export interface ClipBundle {
  clip: LibraryClip;
  detail: ClipDetail;
}

export type ExportSource = "proxy" | "original";

export interface ExportBody {
  clipId: number;
  t0?: number;
  t1?: number;
  source: ExportSource;
  look?: Look;
}

export interface PhoneExport {
  exportId: number;
  /** "queued" | "running" | "done" | "failed" */
  state: string;
  progress: number | null;
  error: string | null;
  fileName: string | null;
  available: boolean;
  bytes: number | null;
  width: number | null;
  height: number | null;
  codec: string | null;
  durationS: number | null;
  source: ExportSource | null;
  clipId: number | null;
  startedAt: number;
  finishedAt: number | null;
}

export interface Estimate {
  durationS: number;
  width: number;
  height: number;
  codec: string;
  bytes: number;
  /** Bytes of the original that come down from the backup first. */
  downloadBytes: number;
  /** A proxy export needs the proxy, which may not be encoded yet. */
  ready: boolean;
}

export interface Backend {
  me(): Promise<{ login: string; version: string }>;
  days(): Promise<DayEntry[]>;
  day(date: string): Promise<DayView>;
  clip(id: number): Promise<ClipBundle>;
  looks(): Promise<LooksView>;
  search(q: string): Promise<SearchResponse>;
  estimate(b: ExportBody): Promise<Estimate>;
  startExport(b: ExportBody): Promise<number>;
  exports(): Promise<PhoneExport[]>;
  export(id: number): Promise<PhoneExport>;
  deleteExport(id: number): Promise<void>;
  mediaUrl(kind: "proxies" | "lrf" | "thumbs" | "luts", name: string, rev?: string): string;
  exportFileUrl(id: number): string;
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
  /** The PC (or Tailscale) is not answering at all. */
  get offline(): boolean {
    return this.status === 0 || this.status === 502 || this.status === 504;
  }
}

async function req<T>(path: string, init?: RequestInit): Promise<T> {
  let r: Response;
  try {
    r = await fetch(path, { credentials: "same-origin", ...init });
  } catch {
    throw new ApiError(0, "Can't reach your PC.");
  }
  if (!r.ok) {
    const text = (await r.text().catch(() => "")).trim();
    throw new ApiError(r.status, text || `${r.status} ${r.statusText}`);
  }
  const text = await r.text();
  if (!text) return undefined as T;
  if (!(r.headers.get("content-type") ?? "").includes("json")) {
    // Something other than the phone listener answered (a proxy's error page).
    throw new ApiError(r.status, "Unexpected reply from the PC. Is Dailies up to date?");
  }
  return JSON.parse(text) as T;
}

function qs(b: Record<string, string | number | undefined>): string {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(b)) if (v !== undefined) p.set(k, String(v));
  return p.toString();
}

export const liveBackend: Backend = {
  me: () => req("/m/api/me"),
  days: () => req("/m/api/days"),
  day: (date) => req(`/m/api/day/${encodeURIComponent(date)}`),
  clip: (id) => req(`/m/api/clip/${id}`),
  looks: () => req("/m/api/looks"),
  search: (q) => req(`/m/api/search?${qs({ q, limit: 40 })}`),
  estimate: (b) =>
    req(
      `/m/api/exports/estimate?${qs({ clipId: b.clipId, t0: b.t0, t1: b.t1, source: b.source })}`,
    ),
  startExport: async (b) =>
    (
      await req<{ exportId: number }>("/m/api/exports", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(b),
      })
    ).exportId,
  exports: () => req("/m/api/exports"),
  export: (id) => req(`/m/api/exports/${id}`),
  deleteExport: (id) => req(`/m/api/exports/${id}`, { method: "DELETE" }),
  mediaUrl: (kind, name, rev) =>
    `/m/media/${kind}/${encodeURIComponent(name)}${rev ? `?v=${encodeURIComponent(rev)}` : ""}`,
  exportFileUrl: (id) => `/m/api/exports/${id}/file`,
};

/** What the player shows: the proxy, else the camera LRF. */
export function playUrl(b: Backend, clip: LibraryClip): string | null {
  if (clip.playable === "proxy") {
    return b.mediaUrl("proxies", `${clip.id}.mp4`, clip.proxyRev ?? undefined);
  }
  if (clip.playable === "lrf") return b.mediaUrl("lrf", `${clip.id}.mp4`);
  return null;
}

export function spriteUrl(b: Backend, clip: LibraryClip): string | null {
  return clip.thumbs ? b.mediaUrl("thumbs", `${clip.id}.webp`, clip.thumbs.rev) : null;
}
