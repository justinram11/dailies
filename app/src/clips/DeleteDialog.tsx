// "Remove N clips from the library" (multi-select → Delete, Recently deleted → Delete footage).
// Unticked, the clips go to Recently deleted with their files (undoable). Ticked, their
// footage is deleted from this computer: the service's plan says which clips have no
// verified copy in the backup, and those need the plan's phrase typed before the button
// enables. The service checks everything again when deleting, and may refuse or skip clips;
// both are shown here.
import { useEffect, useId, useMemo, useRef, useState } from "react";
import { api, type DeleteOutcome, type DeletePlan } from "../api";
import { fmtBytes, plural } from "../format";
import { useDialog } from "../people/useDialog";
import { Icon } from "../settings/ui";
import { confirmMatches } from "../selection";

interface Props {
  clipIds: number[];
  /** Open with "Also delete the footage" ticked. */
  initialPurge?: boolean;
  /** The clips are already in Recently deleted: only deleting the footage makes sense. */
  purgeOnly?: boolean;
  onClose: () => void;
  /** After the service answered (the dialog closes unless clips were skipped). */
  onDone: (o: DeleteOutcome, purge: boolean) => void;
}

const errText = (e: unknown) => String(e).replace(/^Error:\s*/, "");

export function DeleteDialog({ clipIds, initialPurge = false, purgeOnly, onClose, onDone }: Props) {
  const [purge, setPurge] = useState(initialPurge || !!purgeOnly);
  const [plan, setPlan] = useState<DeletePlan | null>(null);
  const [checking, setChecking] = useState(true);
  const [typed, setTyped] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<DeleteOutcome | null>(null);
  const [attempt, setAttempt] = useState(0);
  const ref = useDialog<HTMLDivElement>(onClose);
  const id = useId();
  const seq = useRef(0);
  const n = clipIds.length;

  // A fresh plan when the dialog opens and whenever the checkbox changes.
  useEffect(() => {
    const mine = ++seq.current;
    void (async () => {
      setChecking(true);
      try {
        const p = await api.deletePlan(clipIds, purge);
        if (mine === seq.current) setPlan(p);
      } catch (e) {
        if (mine === seq.current) setError(errText(e));
      } finally {
        if (mine === seq.current) setChecking(false);
      }
    })();
  }, [clipIds, purge, attempt]);

  const names = useMemo(
    () => new Map((plan?.clips ?? []).map((c) => [c.id, c.originalName])),
    [plan],
  );
  const current = plan && plan.purge === purge ? plan : null;
  const unbacked = current?.unbacked ?? [];
  const warn = purge && !!current && (unbacked.length > 0 || !current.backupConnected);
  const phrase = purge ? (current?.confirmPhrase ?? null) : null;
  const matches = phrase == null || confirmMatches(typed, phrase);
  const backedUp = (current?.clips ?? []).filter((c) => c.backedUp).length;
  const canGo = !!current && !checking && !busy && !done && matches;

  const go = async () => {
    setBusy(true);
    setError(null);
    try {
      const o = await api.deleteClips(clipIds, purge, phrase != null ? typed : null);
      onDone(o, purge);
      if (o.skipped.length) setDone(o);
      else onClose();
    } catch (e) {
      // Refused (for example the backup changed since the plan): say why, check again.
      setError(errText(e));
      setAttempt((a) => a + 1);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="dialog-scrim" onMouseDown={onClose}>
      <div
        ref={ref}
        className={`dialog clip-delete${purge ? " dialog--danger" : ""}`}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={`${id}-title`}
        aria-describedby={`${id}-what`}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <h2 id={`${id}-title`}>
          {purgeOnly
            ? `Delete the footage of ${plural(n, "clip")}`
            : `Remove ${plural(n, "clip")} from the library`}
        </h2>
        {!purgeOnly && (
          <label className={`clip-delete__option${purge ? " clip-delete__option--on" : ""}`}>
            <input
              type="checkbox"
              checked={purge}
              disabled={busy || !!done}
              onChange={(e) => {
                setPurge(e.target.checked);
                setTyped("");
                setError(null);
              }}
            />
            <span>
              <span className="clip-delete__option-title">
                Also delete the footage from this computer
              </span>
              <span className="clip-delete__option-hint muted">
                Frees disk space. Deleted footage can&apos;t be undone.
              </span>
            </span>
          </label>
        )}

        {/* What happens, place by place: the library, this computer, the backup. */}
        <dl id={`${id}-what`} className="dialog__facts clip-delete__facts">
          <dt>Library</dt>
          <dd>
            {purgeOnly
              ? `${n === 1 ? "This clip is" : "These clips are"} already out of the library, the days and search.`
              : `${n === 1 ? "The clip leaves" : "The clips leave"} the library, the days and search.`}
          </dd>
          <dt>This computer</dt>
          {!purge ? (
            <dd>
              The files are kept in <b>Recently deleted</b> (Library → Recently deleted). Restore
              them there, or Undo right after.
            </dd>
          ) : (
            <dd className="clip-delete__gone">
              <b>
                The footage is deleted{current ? `, freeing ${fmtBytes(current.freesBytes)}` : ""}.
              </b>{" "}
              This can&apos;t be undone.
            </dd>
          )}
          <dt>Drive backup</dt>
          <dd>
            Always kept: nothing here deletes from your Google Drive backup.
            {purge && current && backedUp > 0 && (
              <>
                {" "}
                {backedUp === n
                  ? n === 1
                    ? "This clip has a copy there"
                    : `All ${n} clips have a copy there`
                  : `${backedUp} of ${n} clips have a copy there`}
                , to bring back with Recently deleted → Restore from backup.
              </>
            )}
          </dd>
        </dl>

        {checking && (
          <p className="clip-delete__checking muted" role="status">
            <span className="clip-spinner" aria-hidden="true" />
            {purge ? "Checking the backup…" : "Checking…"}
          </p>
        )}

        {purge && current && warn && (
          <div className="clip-delete__warn" role="alert">
            <p className="clip-delete__warn-title">
              <Icon name="warn" size={18} />
              <span>
                {unbacked.length === 0
                  ? "Backup isn’t connected"
                  : unbacked.length === n
                    ? n === 1
                      ? "This clip is not in your backup"
                      : `None of these ${n} clips are in your backup`
                    : `${unbacked.length} of these ${n} clips ${unbacked.length === 1 ? "is" : "are"} not in your backup`}
              </span>
            </p>
            <p className="clip-delete__warn-lead">
              {unbacked.length > 0
                ? `Deleting ${unbacked.length === 1 ? "it" : "them"} from this computer deletes the only copy.`
                : "Deleting the footage from this computer deletes the only copy."}
            </p>
            {current.remoteError && (
              <p>
                The backup couldn&apos;t be checked right now ({current.remoteError}), so these
                clips count as not backed up.
              </p>
            )}
            {!current.backupConnected && unbacked.length > 0 && <p>Backup isn&apos;t connected.</p>}
            {unbacked.length > 0 && (
              <ul
                className="clip-delete__list"
                aria-label={unbacked.length === 1 ? "The only copy" : "The only copies"}
              >
                {unbacked.slice(0, 50).map((u) => (
                  <li key={u}>{names.get(u) ?? `Clip ${u}`}</li>
                ))}
                {unbacked.length > 50 && <li>and {unbacked.length - 50} more</li>}
              </ul>
            )}
            {phrase != null && (
              <label className="clip-delete__typed" htmlFor={`${id}-typed`}>
                <span>
                  Type <b className="clip-delete__phrase">{phrase}</b> to confirm
                </span>
                <input
                  id={`${id}-typed`}
                  type="text"
                  autoComplete="off"
                  spellCheck={false}
                  value={typed}
                  disabled={busy || !!done}
                  aria-invalid={typed.length > 0 && !matches}
                  onChange={(e) => setTyped(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && canGo) void go();
                  }}
                />
              </label>
            )}
          </div>
        )}

        {error && (
          <p className="callout callout--error clip-delete__error" role="alert">
            {error}
          </p>
        )}

        {done && done.skipped.length > 0 && (
          <div className="callout callout--warn clip-delete__skipped" role="status">
            <p>
              {purge
                ? `Deleted the footage of ${plural(done.purged.length, "clip")}.`
                : `Removed ${plural(done.deleted.length, "clip")}.`}{" "}
              {done.skipped.length === 1 ? "This one was" : "These were"} left alone:
            </p>
            <ul className="clip-delete__list">
              {done.skipped.map((s) => (
                <li key={s.clipId}>
                  <b>{names.get(s.clipId) ?? `Clip ${s.clipId}`}</b>: {s.reason}
                </li>
              ))}
            </ul>
          </div>
        )}

        <div className="dialog__actions">
          {done ? (
            <button data-autofocus className="button--primary" onClick={onClose}>
              Close
            </button>
          ) : (
            <>
              <button data-autofocus onClick={onClose}>
                Cancel
              </button>
              <button
                className={purge ? "button--danger-solid" : "button--primary"}
                disabled={!canGo}
                onClick={() => void go()}
              >
                {busy
                  ? purge
                    ? "Deleting…"
                    : "Removing…"
                  : purge
                    ? `Delete footage of ${plural(n, "clip")}`
                    : `Remove ${plural(n, "clip")}`}
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
