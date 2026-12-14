import { useCallback, useEffect, useState } from "react";
import { api, type ClipRow, type IngestEvent, type IngestSummary } from "../api";
import { plural } from "../format";
import "../clips/Clips.css";

function describe(ev: IngestEvent): string {
  switch (ev.type) {
    case "requested":
      return `Detected ${ev.label ?? ev.root}`;
    case "started":
      return `Importing ${ev.clipsTotal} clips from ${ev.root} (${(ev.bytesToCopy / 1e9).toFixed(2)} GB to copy)`;
    case "progress":
      return `${ev.phase === "verifying" ? "Verifying" : "Copying"} ${ev.current}: ${ev.filesDone}/${ev.filesTotal} files, ${(ev.bytesDone / 1e9).toFixed(2)} / ${(ev.bytesToCopy / 1e9).toFixed(2)} GB`;
    case "pausedForSpace":
      return ev.message;
    case "finished": {
      const back = ev.summary.clipsUndeleted ?? 0;
      return `Imported ${ev.summary.clipsNew} new clips${back > 0 ? ` (${plural(back, "previously deleted clip")} brought back)` : ""}`;
    }
    case "failed":
      return `Import stopped: ${ev.error}`;
    case "processing":
      return `Processing ${plural(ev.clips, "clip")}: ${plural(ev.jobsPending, "step")} to go`;
    case "ready":
      return `Ready: ${ev.clips} clips processed`;
  }
}

function fmtTime(c: ClipRow): string {
  if (c.startUtc == null) return "";
  // Shown in the clip's display zone (P2-T5), not the viewer's.
  const local = new Date(c.startUtc + (c.tzOffsetMin ?? 0) * 60_000);
  return local.toISOString().slice(0, 19).replace("T", " ");
}

/** Minimal import panel (Phase 2): folder import, live progress, the clip list. */
export function Ingest() {
  const [path, setPath] = useState("");
  const [verifyFull, setVerifyFull] = useState(false);
  const [status, setStatus] = useState<string | null>(null);
  const [clips, setClips] = useState<ClipRow[]>([]);
  const [error, setError] = useState<string | null>(null);
  /** The last finished import, when it skipped clips deleted from the library before. */
  const [skipped, setSkipped] = useState<{ root: string; count: number } | null>(null);
  const [importingDeleted, setImportingDeleted] = useState(false);

  const refresh = useCallback(async () => {
    try {
      setClips(await api.listClips());
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    // Initial load: the state is set after the await, not synchronously.
    void (async () => {
      await Promise.resolve();
      await refresh();
    })();
    // The root of the import in progress (older summaries don't carry it).
    let root = "";
    const unlisten = api.onIngestEvent((ev) => {
      setStatus(describe(ev));
      if (ev.type === "requested" || ev.type === "started") {
        root = ev.root;
        setSkipped(null);
      }
      if (ev.type === "finished") {
        const s: IngestSummary = ev.summary;
        const count = s.clipsDeletedSkipped ?? 0;
        setSkipped(count > 0 ? { root: s.root ?? root, count } : null);
      }
      if (ev.type === "finished" || ev.type === "ready") void refresh();
    });
    return () => {
      void unlisten.then((f) => f());
    };
  }, [refresh]);

  return (
    <section>
      <h2>Import</h2>
      <p className="muted">
        Plug in the camera (or a card reader) and it imports by itself. To import a folder, paste
        its path or drop it on this window.
      </p>
      <div className="row">
        <input
          type="text"
          placeholder="C:\path\to\card or folder"
          value={path}
          onChange={(e) => setPath(e.target.value)}
          size={50}
        />
        <label>
          <input
            type="checkbox"
            checked={verifyFull}
            onChange={(e) => setVerifyFull(e.target.checked)}
          />
          Verify card fully
        </label>
        <button
          disabled={!path.trim()}
          onClick={async () => {
            setError(null);
            try {
              await api.importFolder(path.trim(), verifyFull);
            } catch (e) {
              setError(String(e));
            }
          }}
        >
          Import folder
        </button>
      </div>
      {status && <p>{status}</p>}
      {skipped && (
        <p className="callout ingest__skipped" role="status">
          <span>
            <span className="ingest__skipped-title">
              {plural(skipped.count, "previously deleted clip")} skipped
            </span>
            : you removed {skipped.count === 1 ? "it" : "them"} from the library before.
          </span>
          <button
            disabled={importingDeleted || !skipped.root}
            onClick={async () => {
              setError(null);
              setImportingDeleted(true);
              try {
                await api.importFolder(skipped.root, false, true);
                setSkipped(null);
              } catch (e) {
                setError(String(e));
              } finally {
                setImportingDeleted(false);
              }
            }}
          >
            {importingDeleted ? "Importing…" : "Import them anyway"}
          </button>
        </p>
      )}
      {error && <p className="error">{error}</p>}
      <table>
        <thead>
          <tr>
            <th>Clip</th>
            <th>Start (local)</th>
            <th>Time</th>
            <th>Size</th>
            <th>fps</th>
            <th>Slow-mo</th>
            <th>Profile</th>
            <th>ISO</th>
            <th>Shutter</th>
          </tr>
        </thead>
        <tbody>
          {clips.map((c) => (
            <tr key={c.id}>
              <td>{c.originalName}</td>
              <td>{fmtTime(c)}</td>
              <td>
                {c.timeSource}
                {c.timeFlag && (
                  <strong> ({c.timeFlag === "check" ? "check time" : c.timeFlag})</strong>
                )}
              </td>
              <td>
                {c.width}×{c.height}
              </td>
              <td>{c.fps?.toFixed(3)}</td>
              <td>
                {c.slowmoFactor && c.slowmoFactor > 1
                  ? `${c.slowmoFactor}× (${c.captureFps} fps)`
                  : ""}
              </td>
              <td>
                {c.colorProfile}
                {c.colorProfileSource === "heuristic" && " (heuristic, unconfirmed)"}
                {c.colorProfileSource === "user" && " (set by you)"}
                {c.colorProfile === "unknown" && c.colorProfileRaw && ` [${c.colorProfileRaw}]`}
              </td>
              <td>{c.iso}</td>
              <td>{c.shutter}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  );
}
