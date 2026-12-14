// Import indicator in the top bar, on every page: what is importing, how far it is, and the
// moment the card can be unplugged (every file copied and verified: `finished`). Click for
// the details. Fed by `ingest-event`s, after replaying `ingest_recent` so a window opened
// mid-import shows where it is. State logic: importState.ts.
import { useCallback, useEffect, useId, useRef, useState } from "react";
import { api } from "../api";
import { fmtBytes, fmtEta, fmtSpeed, plural } from "../format";
import { Icon, Meter, type Tone } from "../settings/ui";
import {
  announcement,
  chipText,
  isBusy,
  reduceImport,
  replayImport,
  type ImportState,
} from "./importState";
import "./ImportIndicator.css";

function tone(s: ImportState): Tone {
  switch (s.phase) {
    case "done":
      return "ok";
    case "disconnected":
    case "paused":
      return "warn";
    case "failed":
      return "error";
    default:
      return "accent";
  }
}

function Glyph({ s }: { s: ImportState }) {
  if (isBusy(s)) return <span className="import-chip__spinner" aria-hidden="true" />;
  if (s.phase === "done") return <Icon name="check" size={14} />;
  if (s.phase === "failed") return <Icon name="error" size={14} />;
  return <Icon name="warn" size={14} />;
}

function title(s: ImportState): string {
  switch (s.phase) {
    case "done":
      return `Imported from ${s.source}`;
    case "disconnected":
      return `${s.source} disconnected`;
    case "paused":
      return `Import from ${s.source} paused`;
    case "failed":
      return `Import from ${s.source} stopped`;
    default:
      return `Importing from ${s.source}`;
  }
}

function Details({
  s,
  onOpenStatus,
  onDismiss,
}: {
  s: ImportState;
  onOpenStatus: () => void;
  onDismiss: () => void;
}) {
  const c = s.counts;
  const left = Math.max(0, c.bytesToCopy - c.bytesDone);
  const busy = isBusy(s);
  const r = s.result;
  const p = s.processing;
  return (
    <>
      <div className="import-pop__head">
        <Glyph s={s} />
        <h2 className="import-pop__title">{title(s)}</h2>
      </div>
      {busy && (
        <>
          <p className="import-pop__lead">
            {s.phase === "detected"
              ? s.resumed
                ? "Plugged back in: picking up where it stopped."
                : "Found camera media. Starting…"
              : s.phase === "scanning"
                ? "Checking which clips are new…"
                : s.phase === "verifying"
                  ? "Re-reading the copy to check it matches the card."
                  : "Copying from the card. Don't unplug it yet."}
          </p>
          {c.bytesToCopy > 0 && (
            <Meter
              value={c.bytesDone}
              max={c.bytesToCopy}
              label={`Copied ${fmtBytes(c.bytesDone)} of ${fmtBytes(c.bytesToCopy)}`}
            />
          )}
          <dl className="import-pop__facts">
            {c.clipsTotal > 0 && (
              <>
                <dt>Clips</dt>
                <dd>
                  {Math.min(c.clipsDone, c.clipsTotal)} of {c.clipsTotal} done
                </dd>
              </>
            )}
            {c.bytesToCopy > 0 && (
              <>
                <dt>Data</dt>
                <dd>
                  {fmtBytes(c.bytesDone)} of {fmtBytes(c.bytesToCopy)} · {fmtBytes(left)} left
                </dd>
              </>
            )}
            {(s.phase === "copying" || s.phase === "verifying") && (
              <>
                <dt>Time left</dt>
                <dd>
                  {fmtEta(s.etaS) ?? "Estimating…"}
                  {s.speed ? ` · ${fmtSpeed(s.speed)}` : ""}
                </dd>
              </>
            )}
            {s.current && (s.phase === "copying" || s.phase === "verifying") && (
              <>
                <dt>{s.phase === "verifying" ? "Verifying" : "Copying"}</dt>
                <dd className="import-pop__file" title={s.current}>
                  {s.current}
                </dd>
              </>
            )}
          </dl>
        </>
      )}
      {s.phase === "done" && r && (
        <>
          <p className="import-pop__lead">
            {s.removable ? (
              <>
                <strong>Safe to unplug {s.source}.</strong> Every file is copied and verified.
              </>
            ) : (
              "Every file is copied and verified."
            )}
          </p>
          <dl className="import-pop__facts">
            <dt>Imported</dt>
            <dd>
              {r.imported > 0 ? plural(r.imported, "new clip") : "Nothing new"}
              {r.broughtBack > 0 && ` (${plural(r.broughtBack, "deleted clip")} brought back)`}
            </dd>
            <dt>Skipped</dt>
            <dd>
              {r.alreadyHad + r.deletedSkipped === 0
                ? "None"
                : [
                    r.alreadyHad > 0 && `${plural(r.alreadyHad, "clip")} already in the library`,
                    r.deletedSkipped > 0 &&
                      `${plural(r.deletedSkipped, "previously deleted clip")}`,
                  ]
                    .filter(Boolean)
                    .join(", ")}
            </dd>
            <dt>Failed</dt>
            <dd>None</dd>
            {p && (
              <>
                <dt>Processing</dt>
                <dd>
                  {p.ready
                    ? `Ready: ${plural(p.clips, "clip")}${p.jobsFailed > 0 ? ` (${plural(p.jobsFailed, "step")} need attention)` : ""}`
                    : `${plural(p.clips, "clip")}${p.jobsPending > 0 ? ` · ${plural(p.jobsPending, "step")} to go` : "…"}`}
                </dd>
              </>
            )}
          </dl>
        </>
      )}
      {s.phase === "disconnected" && (
        <p className="import-pop__lead">
          The card or camera went away mid-copy. <strong>Plug it back in to resume</strong>; nothing
          is lost: verified clips are kept and the rest is copied again.
          {c.clipsTotal > 0 &&
            ` ${Math.min(c.clipsDone, c.clipsTotal)} of ${c.clipsTotal} clips were done.`}
        </p>
      )}
      {(s.phase === "paused" || s.phase === "failed") && s.message && (
        <p className={`import-pop__lead${s.phase === "failed" ? " import-pop__lead--error" : ""}`}>
          {s.message}
        </p>
      )}
      <div className="import-pop__actions">
        <button onClick={onOpenStatus}>Open Status</button>
        {!busy && (
          <button className="button--quiet" onClick={onDismiss}>
            Dismiss
          </button>
        )}
      </div>
    </>
  );
}

export function ImportIndicator({ onOpenStatus }: { onOpenStatus: () => void }) {
  const [s, setS] = useState<ImportState | null>(null);
  const [open, setOpen] = useState(false);
  const [said, setSaid] = useState("");
  const chipRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const popId = useId();

  useEffect(() => {
    let live = true;
    // Events that arrive while `ingest_recent` is answering are applied after it.
    const early: Parameters<typeof reduceImport>[1][] = [];
    let replayed = false;
    const un = api.onIngestEvent((ev) => {
      if (!replayed) early.push(ev);
      else setS((prev) => reduceImport(prev, ev));
    });
    void (async () => {
      let recent: Parameters<typeof reduceImport>[1][] = [];
      try {
        recent = await api.ingestRecent();
      } catch {
        /* an older service: events only */
      }
      if (!live) return;
      replayed = true;
      setS(replayImport([...recent, ...early]));
    })();
    return () => {
      live = false;
      void un.then((f) => f());
    };
  }, []);

  // Announce state changes, not progress: the text only changes with the phase.
  // (Kept while copying, whose own text is empty; adjusted during render, not in an effect.)
  const text = announcement(s);
  if (text && text !== said) setSaid(text);

  const close = useCallback((refocus: boolean) => {
    setOpen(false);
    if (refocus) chipRef.current?.focus();
  }, []);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        close(true);
      }
    };
    const onDown = (e: PointerEvent) => {
      const t = e.target as Node;
      if (!popRef.current?.contains(t) && !chipRef.current?.contains(t)) close(false);
    };
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", onDown);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", onDown);
    };
  }, [open, close]);

  const busy = isBusy(s);
  const c = s?.counts;
  const showBar =
    s != null && (s.phase === "copying" || s.phase === "verifying") && (c?.bytesToCopy ?? 0) > 0;
  const pct = showBar && c ? Math.min(100, (c.bytesDone / c.bytesToCopy) * 100) : 0;
  const chip = s ? chipText(s) : null;
  const eta = s && busy ? fmtEta(s.etaS) : null;
  const processing =
    s?.phase === "done" && s.processing && !s.processing.ready
      ? `Processing ${plural(s.processing.clips, "clip")}…`
      : null;

  return (
    <div className="import-ind">
      <span className="visually-hidden" role="status" aria-live="polite">
        {said}
      </span>
      {s && chip && (
        <>
          <button
            ref={chipRef}
            className={`import-chip import-chip--${tone(s)}`}
            aria-expanded={open}
            aria-controls={open ? popId : undefined}
            aria-haspopup="dialog"
            aria-label={`${title(s)}: ${chip.long}. Show details`}
            onClick={() => setOpen((o) => !o)}
          >
            <Glyph s={s} />
            <span className="import-chip__source">{s.source}</span>
            <span className="import-chip__long">{chip.long}</span>
            <span className="import-chip__short">{chip.short}</span>
            {eta && <span className="import-chip__extra">· {eta} left</span>}
            {processing && <span className="import-chip__extra">· {processing}</span>}
            {showBar && (
              <span className="import-chip__bar" aria-hidden="true">
                <span style={{ width: `${pct}%` }} />
              </span>
            )}
          </button>
          {open && (
            <div ref={popRef} id={popId} className="import-pop" role="dialog" aria-label={title(s)}>
              <Details
                s={s}
                onOpenStatus={() => {
                  close(false);
                  onOpenStatus();
                }}
                onDismiss={() => {
                  close(false);
                  setS(null);
                }}
              />
            </div>
          )}
        </>
      )}
    </div>
  );
}
