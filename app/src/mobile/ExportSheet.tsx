// Export sheet (P12-T5, D81): proxy 1080p (fast) or original up to 4K (best), the look,
// the range, an estimate before starting, progress (including the download from the
// backup), then Save to Photos or Download.
import { useEffect, useRef, useState } from "react";
import type { Look } from "../api";
import { fmtBytes, fmtTimecode } from "../format";
import type { Estimate, ExportSource, LibraryClip, PhoneExport } from "./api";
import { usePhone } from "./context";
import { LOOK_LABEL, type Range } from "./logic";
import { canShareFiles, fetchFile, SHARE_MAX_BYTES, shareFile } from "./share";
import { Icon } from "./ui";

interface Props {
  clip: LibraryClip;
  range: Range;
  look: Look | undefined;
  lookChoices: Look[];
  onClose: () => void;
}

export function ExportSheet({ clip, range, look: initialLook, lookChoices, onClose }: Props) {
  const { backend } = usePhone();
  const proxyPossible = clip.playable === "proxy";
  const [source, setSource] = useState<ExportSource>(proxyPossible ? "proxy" : "original");
  const [look, setLook] = useState<Look | undefined>(initialLook);
  const [est, setEst] = useState<Record<ExportSource, Estimate | null>>({
    proxy: null,
    original: null,
  });
  const [exportId, setExportId] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const body = {
    clipId: clip.id,
    t0: range.t0 ?? undefined,
    t1: range.t1 ?? undefined,
  };

  useEffect(() => {
    let live = true;
    for (const s of ["proxy", "original"] as const) {
      backend
        .estimate({ ...body, source: s })
        .then((e) => live && setEst((o) => ({ ...o, [s]: e })))
        .catch(() => {});
    }
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [backend, clip.id, range.t0, range.t1]);

  const start = async () => {
    setError(null);
    try {
      setExportId(await backend.startExport({ ...body, source, look }));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const e = est[source];
  const proxyReady = proxyPossible && (est.proxy?.ready ?? true);
  const whole = range.t0 == null && range.t1 == null;
  const t0 = range.t0 ?? 0;
  const t1 = range.t1 ?? clip.durationS ?? 0;

  return (
    <div className="m-sheet-backdrop" onClick={onClose}>
      <div
        className="m-sheet"
        role="dialog"
        aria-label="Export"
        onClick={(ev) => ev.stopPropagation()}
      >
        <div className="m-sheet__head">
          <h2>Export</h2>
          <button className="m-icon-btn" onClick={onClose} aria-label="Close">
            <Icon name="close" />
          </button>
        </div>

        {exportId == null ? (
          <>
            <p className="m-sheet__what">
              {whole
                ? `Whole clip · ${fmtTimecode(t1)}`
                : `${fmtTimecode(t0)} – ${fmtTimecode(t1)} · ${fmtTimecode(t1 - t0)}`}
            </p>
            <div className="m-choices" role="radiogroup" aria-label="Quality">
              <SourceChoice
                on={source === "proxy"}
                disabled={!proxyReady}
                title="Proxy · 1080p"
                note={
                  !proxyPossible || !proxyReady
                    ? "The proxy isn't encoded yet"
                    : est.proxy
                      ? `Fast · about ${fmtBytes(est.proxy.bytes)}`
                      : "Fast"
                }
                onPick={() => setSource("proxy")}
              />
              <SourceChoice
                on={source === "original"}
                title={`Original · ${est.original ? `${Math.min(est.original.width, est.original.height)}p` : "4K"}`}
                note={
                  est.original
                    ? `Best · about ${fmtBytes(est.original.bytes)}${
                        est.original.downloadBytes
                          ? ` · downloads ${fmtBytes(est.original.downloadBytes)} from your backup first`
                          : ""
                      }`
                    : "Best"
                }
                onPick={() => setSource("original")}
              />
            </div>
            {lookChoices.length > 1 && look && (
              <div className="m-sheet__row">
                <span className="m-label">Look</span>
                <div className="m-seg" role="radiogroup" aria-label="Look">
                  {lookChoices.map((l) => (
                    <button
                      key={l}
                      role="radio"
                      aria-checked={look === l}
                      className={look === l ? "is-on" : ""}
                      onClick={() => setLook(l)}
                    >
                      {LOOK_LABEL[l]}
                    </button>
                  ))}
                </div>
              </div>
            )}
            {e && (
              <p className="m-faint m-sheet__fine">
                {e.width}×{e.height} · {e.codec === "hevc" ? "HEVC" : "H.264"} · MP4
              </p>
            )}
            {error && <p className="m-error">{error}</p>}
            <button
              className="m-btn m-btn--primary m-btn--block"
              onClick={() => void start()}
              disabled={source === "proxy" && !proxyReady}
            >
              Export
            </button>
          </>
        ) : (
          <Progress
            exportId={exportId}
            downloadFirst={source === "original" ? (est.original?.downloadBytes ?? 0) : 0}
            onDone={onClose}
          />
        )}
      </div>
    </div>
  );
}

function SourceChoice({
  on,
  disabled,
  title,
  note,
  onPick,
}: {
  on: boolean;
  disabled?: boolean;
  title: string;
  note: string;
  onPick: () => void;
}) {
  return (
    <button
      role="radio"
      aria-checked={on}
      disabled={disabled}
      className={`m-choice${on ? " is-on" : ""}`}
      onClick={onPick}
    >
      <span className="m-choice__radio" />
      <span className="m-choice__text">
        <span className="m-choice__title">{title}</span>
        <span className="m-choice__note">{note}</span>
      </span>
    </button>
  );
}

/** Polls one export to the end, then gets the file to the phone. */
export function Progress({
  exportId,
  downloadFirst,
  onDone,
}: {
  exportId: number;
  downloadFirst: number;
  onDone?: () => void;
}) {
  const { backend } = usePhone();
  const [x, setX] = useState<PhoneExport | null>(null);
  const [pollError, setPollError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    let t = 0;
    const poll = async () => {
      try {
        const v = await backend.export(exportId);
        if (!live) return;
        setX(v);
        setPollError(null);
        if (v.state === "done" || v.state === "failed") return;
      } catch (e) {
        if (live) setPollError(e instanceof Error ? e.message : String(e));
      }
      if (live) t = window.setTimeout(poll, 1000);
    };
    void poll();
    return () => {
      live = false;
      window.clearTimeout(t);
    };
  }, [backend, exportId]);

  const cancel = async () => {
    await backend.deleteExport(exportId).catch(() => {});
    onDone?.();
  };

  if (!x || x.state === "queued" || x.state === "running") {
    const p = x?.progress ?? 0;
    const downloading = downloadFirst > 0 && p <= 0;
    return (
      <div className="m-progress">
        <p>
          {downloading
            ? `Downloading the original from your backup (${fmtBytes(downloadFirst)})…`
            : `Rendering on your PC… ${Math.round(p * 100)}%`}
        </p>
        <div className={`m-bar${downloading ? " m-bar--busy" : ""}`}>
          <div style={{ width: `${Math.round(p * 100)}%` }} />
        </div>
        {pollError && <p className="m-note">Lost touch with the PC; retrying… ({pollError})</p>}
        <p className="m-faint">You can close this; the export keeps going on the PC.</p>
        <button className="m-btn m-btn--quiet" onClick={() => void cancel()}>
          Cancel export
        </button>
      </div>
    );
  }
  if (x.state === "failed") {
    return (
      <div className="m-progress">
        <p className="m-error">Export failed: {x.error ?? "unknown error"}</p>
      </div>
    );
  }
  return <Deliver x={x} />;
}

/** A finished export: Save to Photos (share sheet) and Download. */
export function Deliver({ x }: { x: PhoneExport }) {
  const { backend } = usePhone();
  const url = backend.exportFileUrl(x.exportId);
  const name = x.fileName ?? `export-${x.exportId}.mp4`;
  const canShare = canShareFiles();
  const tooBig = (x.bytes ?? 0) > SHARE_MAX_BYTES;
  const shareable = canShare && !tooBig;
  const [file, setFile] = useState<File | null>(null);
  const [got, setGot] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const abort = useRef<AbortController | null>(null);

  useEffect(() => {
    if (!shareable || !x.available) return;
    const ac = new AbortController();
    abort.current = ac;
    fetchFile(url, name, setGot, ac.signal)
      .then(setFile)
      .catch((e) => !ac.signal.aborted && setError(String(e)));
    return () => ac.abort();
  }, [shareable, url, name, x.available]);

  if (!x.available) {
    return <p className="m-note">This export was deleted from the PC (they're kept for a week).</p>;
  }
  return (
    <div className="m-progress">
      <p>
        Ready · {fmtBytes(x.bytes ?? 0)}
        {x.width ? ` · ${x.width}×${x.height}` : ""}
      </p>
      {shareable && (
        <button
          className="m-btn m-btn--primary m-btn--block"
          disabled={!file}
          onClick={() =>
            file &&
            void shareFile(file)
              .then((ok) => ok && setSaved(true))
              .catch((e) => setError(String(e)))
          }
        >
          <Icon name="share" />
          {file
            ? saved
              ? "Share again"
              : "Save to Photos"
            : `Getting it ready… ${Math.round(got * 100)}%`}
        </button>
      )}
      <a className="m-btn m-btn--block" href={url} download={name}>
        <Icon name="download" /> Download
      </a>
      {error && <p className="m-error">{error}</p>}
      {canShare && tooBig && (
        <p className="m-faint">
          Too large to hand to Photos from here: download it, then save it from the Files app.
        </p>
      )}
    </div>
  );
}
