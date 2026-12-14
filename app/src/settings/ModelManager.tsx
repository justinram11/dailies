// Model downloads (P10-T1): groups of model files with their sizes, what each switches on,
// licence notes, a checkbox per group, and progress per group and per file. Downloads are
// resumable and SHA-256 verified in the service; this only shows them. Used by the first-run
// wizard and Settings → Models.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { fmtBytes, fmtEta, fmtSpeed, plural } from "../format";
import { settingsApi, type ModelFileView, type ModelsView } from "./settingsApi";
import { Icon, Meter } from "./ui";

/** Bytes a file needs in all (archive members share one download). */
function fullBytes(f: ModelFileView): number {
  return f.downloadBytes ?? f.bytes;
}

/** Bytes of a file that are here already: all of it, the live download, or the part kept
 * from an interrupted one. */
function haveBytes(f: ModelFileView): number {
  if (f.present) return fullBytes(f);
  const d = f.download;
  if (d && (d.state === "downloading" || d.state === "verifying" || d.state === "done"))
    return Math.min(fullBytes(f), Math.max(d.done, 0));
  return Math.min(fullBytes(f), Math.max(f.partialBytes, d?.done ?? 0));
}

function isActive(f: ModelFileView): boolean {
  return f.download != null && ["queued", "downloading", "verifying"].includes(f.download.state);
}

function fileState(f: ModelFileView): string {
  const d = f.download;
  if (f.present && (!d || d.state === "done")) return "Installed";
  const part = haveBytes(f);
  const paused = part > 0 ? `Paused at ${fmtBytes(part)}` : "Not installed";
  if (!d) return paused;
  switch (d.state) {
    case "queued":
      return part > 0 ? `Waiting · resumes at ${fmtBytes(part)}` : "Waiting";
    case "downloading":
      return d.total ? `${fmtBytes(d.done)} of ${fmtBytes(d.total)}` : fmtBytes(d.done);
    case "verifying":
      return "Checking the file…";
    case "done":
      return "Installed";
    case "cancelled":
      return part > 0 ? `${paused} · resumes from there` : "Paused";
    case "failed":
      return `Failed: ${d.error ?? "unknown error"}`;
    default:
      return d.state;
  }
}

/** Download speed over the last few seconds, sampled once a second while running. */
function useSpeed(bytes: number, running: boolean): number | null {
  const latest = useRef(bytes);
  useEffect(() => {
    latest.current = bytes;
  }, [bytes]);
  const [speed, setSpeed] = useState<number | null>(null);
  useEffect(() => {
    if (!running) return;
    const samples: [number, number][] = [[performance.now(), latest.current]];
    const timer = setInterval(() => {
      const now = performance.now();
      const b = latest.current;
      samples.push([now, b]);
      while (samples.length > 2 && now - samples[0]![0] > 8000) samples.shift();
      const [t0, b0] = samples[0]!;
      setSpeed(b > b0 ? ((b - b0) / (now - t0)) * 1000 : null);
    }, 1000);
    return () => {
      clearInterval(timer);
      setSpeed(null);
    };
  }, [running]);
  return running ? speed : null;
}

export function ModelManager({
  compact = false,
  onBusyChange,
}: {
  /** Wizard layout: no file rows until a download starts. */
  compact?: boolean;
  onBusyChange?: (busy: boolean) => void;
}) {
  const [view, setView] = useState<ModelsView | null>(null);
  const [picked, setPicked] = useState<Set<string> | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      const v = await settingsApi.modelsView();
      setView(v);
      setPicked(
        (p) =>
          p ??
          new Set(
            v.groups
              .filter((g) => g.recommended)
              .filter((g) => v.files.some((f) => f.group === g.id && !f.present))
              .map((g) => g.id),
          ),
      );
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    void (async () => {
      await Promise.resolve();
      await refresh();
    })();
    const un = settingsApi.onModelEvent((ev) => {
      if (ev.type === "idle") {
        void refresh();
        return;
      }
      setView((v) =>
        v
          ? {
              ...v,
              busy: true,
              files: v.files.map((f) =>
                f.id === ev.id
                  ? { ...f, download: ev.state, present: f.present || ev.state.state === "done" }
                  : f,
              ),
            }
          : v,
      );
    });
    return () => void un.then((f) => f());
  }, [refresh]);

  const busy = view?.busy ?? false;
  useEffect(() => onBusyChange?.(busy), [busy, onBusyChange]);

  const selectedFiles = useMemo(
    () => view?.files.filter((f) => picked?.has(f.group) && !f.present) ?? [],
    [view, picked],
  );
  /** What this run is fetching: the files with a live download state. */
  const runFiles = useMemo(
    () => view?.files.filter((f) => f.download && f.download.state !== "cancelled") ?? [],
    [view],
  );
  const need = selectedFiles.reduce((n, f) => n + Math.max(0, fullBytes(f) - haveBytes(f)), 0);
  const resuming = selectedFiles.some((f) => haveBytes(f) > 0);
  const failed = selectedFiles.filter((f) => f.download?.state === "failed").length;
  const free = view?.freeBytes ?? null;
  const runTotal = runFiles.reduce((n, f) => n + fullBytes(f), 0);
  const runDone = runFiles.reduce((n, f) => n + haveBytes(f), 0);
  const speed = useSpeed(runDone, busy);

  if (!view || !picked)
    return error ? (
      <p className="callout callout--error" role="alert">
        {error}
      </p>
    ) : (
      <div className="models" aria-hidden="true">
        <div className="models__group models__group--loading skeleton" />
        <div className="models__group models__group--loading skeleton" />
        <div className="models__group models__group--loading skeleton" />
      </div>
    );

  const tooBig = free != null && need > free;
  const left = Math.max(0, runTotal - runDone);

  return (
    <div className="models">
      {error && (
        <p className="callout callout--error" role="alert">
          {error}
        </p>
      )}
      <ul className="models__groups">
        {view.groups.map((g) => {
          const files = view.files.filter((f) => f.group === g.id);
          const installed = files.every((f) => f.present);
          const size = files.reduce((n, f) => n + fullBytes(f), 0);
          const have = files.reduce((n, f) => n + haveBytes(f), 0);
          const active = files.some(isActive);
          const downloading = files.some(
            (f) => f.download?.state === "downloading" || f.download?.state === "verifying",
          );
          const anyFailed = files.some((f) => f.download?.state === "failed");
          const partial = !installed && have > 0;
          const checked = installed || picked.has(g.id);
          return (
            <li
              key={g.id}
              className={`models__group${installed ? " models__group--installed" : ""}${checked && !installed ? " models__group--picked" : ""}`}
            >
              <label className="models__head">
                <input
                  type="checkbox"
                  checked={checked}
                  disabled={installed || busy}
                  onChange={(e) => {
                    const n = new Set(picked);
                    if (e.target.checked) n.add(g.id);
                    else n.delete(g.id);
                    setPicked(n);
                  }}
                />
                <span className="models__label">
                  <span className="models__name">
                    <b>{g.label}</b>
                    {!g.recommended && <span className="models__tag">Optional</span>}
                  </span>
                  <span className="muted">{g.enables}</span>
                  {g.note && (
                    <span className="models__note">
                      <Icon name="warn" size={14} /> {g.note}
                    </span>
                  )}
                </span>
                <span className="models__size tabular">
                  {installed ? (
                    <span className="models__installed">
                      <Icon name="check" size={14} /> Installed
                    </span>
                  ) : active && !downloading && have === 0 ? (
                    <>
                      {fmtBytes(size)}
                      <span className="models__partial">Waiting</span>
                    </>
                  ) : active ? (
                    `${fmtBytes(have)} of ${fmtBytes(size)}`
                  ) : anyFailed ? (
                    <span className="error">Download failed</span>
                  ) : partial ? (
                    <>
                      {fmtBytes(size)}
                      <span className="models__partial">{fmtBytes(have)} already here</span>
                    </>
                  ) : (
                    fmtBytes(size)
                  )}
                </span>
              </label>
              {(downloading || partial) && (
                <div className="models__meter">
                  <Meter
                    value={have}
                    max={size}
                    tone={active ? "accent" : "neutral"}
                    label={`${g.label}: ${active ? "downloading" : "paused"}`}
                  />
                </div>
              )}
              {(!compact || active || files.some((f) => f.download)) && (
                <ul className="models__files">
                  {files.map((f) => (
                    <li
                      key={f.id}
                      className={`models__file models__file--${f.download?.state ?? (f.present ? "done" : "none")}`}
                    >
                      <span className="models__path" title={`${f.path} · ${f.source}`}>
                        {f.path}
                      </span>
                      <span className="tabular models__filesize">{fmtBytes(f.bytes)}</span>
                      <span className="models__state tabular">{fileState(f)}</span>
                    </li>
                  ))}
                  {!compact && (
                    <li className="muted models__licence">
                      Licence: {g.licence} · {files[0]?.source}
                    </li>
                  )}
                </ul>
              )}
            </li>
          );
        })}
      </ul>

      <div className={`models__actions${busy ? " models__actions--busy" : ""}`}>
        {busy ? (
          <>
            <div className="models__overall" role="status">
              <span className="models__overall-line">
                <b className="tabular">
                  {fmtBytes(runDone)} of {fmtBytes(runTotal)}
                </b>
                <span className="muted tabular">
                  {[
                    runTotal > 0 ? `${Math.floor((runDone / runTotal) * 100)}%` : null,
                    fmtSpeed(speed),
                    speed && left > 0 ? `about ${fmtEta(left / speed)} left` : null,
                  ]
                    .filter(Boolean)
                    .join(" · ")}
                </span>
              </span>
              <Meter value={runDone} max={runTotal} label="All model downloads" />
            </div>
            <button onClick={() => void settingsApi.modelsCancel()}>Pause</button>
          </>
        ) : (
          <>
            <button
              className="button--primary"
              disabled={selectedFiles.length === 0 || tooBig}
              onClick={async () => {
                setError(null);
                try {
                  await settingsApi.modelsDownload(selectedFiles.map((f) => f.id));
                  await refresh();
                } catch (e) {
                  setError(String(e));
                }
              }}
            >
              {selectedFiles.length === 0
                ? "Nothing to download"
                : failed > 0
                  ? `Try again (${fmtBytes(need)})`
                  : resuming
                    ? `Resume download (${fmtBytes(need)} left)`
                    : `Download ${fmtBytes(need)}`}
            </button>
            <span className={tooBig ? "error" : "muted"}>
              {selectedFiles.length > 0 && `${plural(selectedFiles.length, "file")} · `}
              {free != null &&
                (tooBig
                  ? `Not enough space: ${fmtBytes(free)} free, ${fmtBytes(need)} needed`
                  : `${fmtBytes(free)} free on the library drive`)}
            </span>
          </>
        )}
      </div>
      <p className="muted models__foot">
        From Hugging Face and the projects&apos; GitHub releases; each file is checked against its
        SHA-256. {busy ? "Pausing keeps what is here: the download resumes from there." : ""}
        {!busy && resuming ? "Interrupted downloads resume where they stopped." : ""}
      </p>
    </div>
  );
}
