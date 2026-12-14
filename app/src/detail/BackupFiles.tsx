// The clip's files: role, size, local state, verified in the backup (P9 facts, shown as is),
// plus "Download original" for an evicted clip (P9-T5) and "Keep original on this
// computer" (pinned clips are never evicted, P9-T4).
import { useEffect, useState } from "react";
import { api, type ClipDetail } from "../api";
import { fmtBytes } from "../format";

const CARD_ROLES = new Set(["original", "lrf", "aac", "thm", "scr", "other"]);

interface Props {
  detail: ClipDetail;
  /** Something changed (downloaded, pinned): reload the detail and the grid tile. */
  onChanged?: () => void;
  onError?: (e: string) => void;
}

export function BackupFiles({ detail, onChanged, onError }: Props) {
  const clipId = detail.clip.id;
  const state = detail.grid?.backup ?? "off";
  const evicted = detail.files.filter((f) => CARD_ROLES.has(f.role) && f.localState === "evicted");
  const evictedBytes = evicted.reduce((s, f) => s + f.size, 0);
  const [progress, setProgress] = useState<{ bytes: number; total: number } | null>(null);
  const [busy, setBusy] = useState(false);
  const summary =
    evicted.length > 0
      ? "The original is in the backup only (removed here to free space). The proxy and everything Dailies made from it are still here."
      : state === "backed_up"
        ? "Every file from the card is verified in the backup."
        : state === "partial"
          ? "Some files are verified in the backup; the rest are queued."
          : state === "pending"
            ? "Not backed up yet."
            : "Backup is not set up.";

  useEffect(() => {
    if (!busy) return;
    // Per-file progress; summed over the clip's evicted files.
    const done = new Map<number, number>();
    const un = api.onBackupEvent((ev) => {
      if (ev.type === "rehydrateProgress" && "clipId" in ev && ev.clipId === clipId) {
        const e = ev as { fileId: number; bytes: number };
        done.set(e.fileId, e.bytes);
        let bytes = 0;
        done.forEach((b) => (bytes += b));
        setProgress({ bytes, total: evictedBytes });
      }
    });
    return () => {
      void un.then((f) => f());
    };
  }, [busy, clipId, evictedBytes]);

  const download = async () => {
    setBusy(true);
    setProgress({ bytes: 0, total: evictedBytes });
    try {
      const r = await api.downloadOriginals([clipId]);
      if (r.failures.length > 0) onError?.(`Download failed: ${r.failures.join("; ")}`);
    } catch (e) {
      onError?.(String(e));
    } finally {
      setBusy(false);
      setProgress(null);
      onChanged?.();
    }
  };

  const setKeep = async (keep: boolean) => {
    try {
      await api.setKeepLocal([clipId], keep);
      onChanged?.();
    } catch (e) {
      onError?.(String(e));
    }
  };

  return (
    <section className="panel-section">
      <h3>Backup</h3>
      <p className={`backup-summary backup-summary--${evicted.length > 0 ? "evicted" : state}`}>
        {summary}
      </p>
      {evicted.length > 0 && (
        <div className="backup-download">
          <button className="button--primary" disabled={busy} onClick={() => void download()}>
            {busy ? "Downloading…" : `Download original (${fmtBytes(evictedBytes)})`}
          </button>
          {progress && (
            <div className="backup-download__progress" role="status">
              <progress
                value={progress.bytes}
                max={Math.max(progress.total, 1)}
                aria-label="Download progress"
              />
              <span className="muted tabular">
                {progress.bytes > 0
                  ? `${fmtBytes(progress.bytes)} of ${fmtBytes(progress.total)}`
                  : "Starting…"}
              </span>
            </div>
          )}
        </div>
      )}
      <label className="backup-keep">
        <input
          type="checkbox"
          checked={detail.extra.pinned}
          onChange={(e) => void setKeep(e.target.checked)}
        />
        <span>
          Keep original on this computer
          <span className="muted">
            {detail.extra.pinned
              ? "Never removed to free up space."
              : "Tick to stop it being removed when space runs low."}
          </span>
        </span>
      </label>
      <table className="files-table">
        <thead>
          <tr>
            <th>File</th>
            <th>Size</th>
            <th>Here</th>
            <th>Backup</th>
          </tr>
        </thead>
        <tbody>
          {detail.files.map((f) => (
            <tr key={f.id}>
              <td title={f.path}>
                {f.role} <span className="muted">{f.name}</span>
              </td>
              <td>{fmtBytes(f.size)}</td>
              <td>{f.localState === "evicted" ? "in backup" : f.localState}</td>
              <td>
                {f.role === "proxy" || f.role === "audio"
                  ? "library"
                  : f.verified
                    ? "verified"
                    : "–"}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  );
}
