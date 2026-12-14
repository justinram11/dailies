import "./Backup.css";
import { useCallback, useEffect, useId, useRef, useState, type ReactNode, type Ref } from "react";
import {
  api,
  type BackupAlert,
  type BackupStatus,
  type EvictionChange,
  type PlanClip,
  type RestoreReport,
  type StoragePlan,
} from "../api";
import {
  fmtAgo,
  fmtBytes,
  fmtCount,
  fmtDateShort,
  fmtEta,
  fmtSpeed,
  fmtWhen,
  plural,
} from "../format";
import { UndoBar } from "../people/Face";
import { useDialog } from "../people/useDialog";
import { Icon, Meter, Pill, type Tone } from "../settings/ui";

/** Alert kinds, in the user's words. */
const ALERT_TITLE: Record<string, string> = {
  token_invalid: "Google Drive sign-in expired",
  quota_full: "Google Drive is full",
  remote_unreachable: "Backup unreachable",
  audit_mismatch: "Backup copy changed",
  low_disk: "Low disk space",
  unbacked_48h: "Not backed up for over 48 hours",
};
/** Alerts that are a heads-up rather than a broken backup. */
const WARN_KINDS = new Set(["low_disk", "unbacked_48h"]);

function alertTone(a: BackupAlert): "warn" | "error" {
  return WARN_KINDS.has(a.kind) ? "warn" : "error";
}

/** The service's message often starts by repeating the title ("Low disk space: …"). */
function alertBody(a: BackupAlert): string {
  const title = ALERT_TITLE[a.kind];
  if (title && a.message.toLowerCase().startsWith(`${title.toLowerCase()}:`)) {
    const rest = a.message.slice(title.length + 1).trim();
    return rest.charAt(0).toUpperCase() + rest.slice(1);
  }
  return a.message;
}

/** Broken things first, then heads-ups; oldest first within each. */
function sortAlerts(alerts: BackupAlert[]): BackupAlert[] {
  return [...alerts].sort(
    (a, b) =>
      Number(WARN_KINDS.has(a.kind)) - Number(WARN_KINDS.has(b.kind)) || a.firstAt - b.firstAt,
  );
}

/** One card per active alert. `action` adds the button that fixes (or opens) it. */
export function BackupAlerts({
  alerts,
  action,
}: {
  alerts: BackupAlert[];
  action?: (a: BackupAlert) => ReactNode;
}) {
  if (alerts.length === 0) return null;
  return (
    <ul className="backup__alerts" aria-label="Backup alerts">
      {sortAlerts(alerts).map((a) => (
        <li key={a.kind} className={`backup__alert backup__alert--${alertTone(a)}`}>
          <Icon name={alertTone(a)} />
          <div className="backup__alert-text">
            <strong>{ALERT_TITLE[a.kind] ?? a.kind}</strong>
            <span>{alertBody(a)}</span>
            <span className="backup__alert-since" title={fmtWhen(a.firstAt)}>
              Since {fmtAgo(a.firstAt)}
            </span>
          </div>
          {action && <div className="backup__alert-action">{action(a)}</div>}
        </li>
      ))}
    </ul>
  );
}

/** The backup in one word and one line (the header here and the Status page summary). */
function headline(s: BackupStatus): { tone: Tone; word: string; line: string } {
  const c = s.counts;
  if (!s.configured)
    return {
      tone: "warn",
      word: "Not connected",
      line: "Originals are only on this computer.",
    };
  const clips = `${fmtCount(c.clipsBackedUp)} of ${plural(c.clipsTotal, "clip")} backed up`;
  if (s.alerts.some((a) => alertTone(a) === "error"))
    return { tone: "error", word: "Needs attention", line: clips };
  if (s.running) return { tone: "accent", word: "Uploading", line: clips };
  if (c.filesPending > 0) return { tone: "neutral", word: "Waiting to upload", line: clips };
  if (c.clipsTotal === 0)
    return { tone: "neutral", word: "Connected", line: "Nothing to back up yet." };
  return { tone: "ok", word: "Up to date", line: clips };
}

function queueLine(s: BackupStatus): string {
  const c = s.counts;
  if (c.filesPending === 0) return "Nothing waiting";
  const eta = fmtEta(s.etaS);
  const speed = s.running ? fmtSpeed(s.speedBps) : null;
  return [
    `${plural(c.filesPending, "file")} (${fmtBytes(c.bytesPending)}) waiting`,
    eta ? `about ${eta} left` : null,
    speed,
  ]
    .filter(Boolean)
    .join(" · ");
}

function remoteLabel(s: BackupStatus): string {
  return `${s.remoteType === "drive" ? "Google Drive" : "Folder"} · ${s.remote}`;
}

/**
 * The Status page's backup summary: alerts first, then one calm line. The dashboard and
 * every control live in Settings → Backup & storage.
 */
export function BackupSummary({ onOpen }: { onOpen: () => void }) {
  const [b, setB] = useState<BackupStatus | null>(null);
  useEffect(() => {
    const load = async () => setB(await api.backupStatus().catch(() => null));
    void load();
    const t = setInterval(() => void load(), 10000);
    return () => clearInterval(t);
  }, []);
  const h = b ? headline(b) : null;
  return (
    <section>
      <h2>Backup</h2>
      {b && <BackupAlerts alerts={b.alerts} />}
      <div className="backup__summary">
        {b && h ? (
          <>
            <div className="backup__summary-text">
              <span className="backup__summary-line">
                <Pill tone={h.tone}>{h.word}</Pill>
                <span>{h.line}</span>
              </span>
              {b.configured && (
                <span className="muted">
                  {queueLine(b)} · library snapshot {fmtAgo(b.lastSnapshotAt)}
                </span>
              )}
              {b.configured && b.counts.clipsTotal > 0 && (
                <Meter
                  value={b.counts.clipsBackedUp}
                  max={b.counts.clipsTotal}
                  tone={b.counts.clipsBackedUp >= b.counts.clipsTotal ? "ok" : "accent"}
                  label="Clips backed up"
                />
              )}
            </div>
            <button className={b.configured ? undefined : "button--primary"} onClick={onOpen}>
              {b.configured ? "Backup & storage" : "Set up backup"}
            </button>
          </>
        ) : (
          <span className="muted">Checking the backup…</span>
        )}
      </div>
    </section>
  );
}

/**
 * Backup & storage (P9-T1..T7). `mode="full"` is Settings → Backup & storage: alerts, the
 * dashboard tiles, Free up space (eviction on/off behind a preview + confirmation, the
 * threshold, what goes next, recent activity) and the connection. `mode="setup"` is the
 * first-run wizard's step: only connecting (and restoring into an empty library).
 */
export function Backup({ mode = "full" }: { mode?: "full" | "setup" }) {
  const [status, setStatus] = useState<BackupStatus | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [signinUrl, setSigninUrl] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const [restore, setRestore] = useState<RestoreReport | null>(null);
  const [connectOpen, setConnectOpen] = useState(false);
  const storageRef = useRef<HTMLElement>(null);
  const connectRef = useRef<HTMLDetailsElement>(null);

  const refresh = useCallback(async () => {
    try {
      setStatus(await api.backupStatus());
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    void (async () => {
      await Promise.resolve();
      await refresh();
    })();
    const timer = setInterval(() => void refresh(), 5000);
    const unBackup = api.onBackupEvent((ev) => {
      if (ev.type !== "fileProgress" && ev.type !== "rehydrateProgress") void refresh();
    });
    const unUrl = api.onSigninUrl((url) => setSigninUrl(url));
    return () => {
      clearInterval(timer);
      void unBackup.then((f) => f());
      void unUrl.then((f) => f());
    };
  }, [refresh]);

  /** Runs one action; `ok` is what the toast says when it worked. */
  const run = async (label: string, f: () => Promise<unknown>, ok?: string) => {
    setBusy(label);
    setError(null);
    setDone(null);
    try {
      await f();
      if (ok) setDone(ok);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(null);
      setSigninUrl(null);
      await refresh();
    }
  };

  const openConnect = () => {
    setConnectOpen(true);
    requestAnimationFrame(() => {
      connectRef.current?.scrollIntoView({ block: "start", behavior: "smooth" });
      connectRef.current?.querySelector<HTMLElement>("input:not(:disabled)")?.focus();
    });
  };
  const backUpNow = () => void run("now", api.backupNow, "Backup started.");

  if (!status) {
    return (
      <section className="backup">
        {mode === "full" && <h2>Backup &amp; storage</h2>}
        {error ? (
          <p className="callout callout--error" role="alert">
            {error}
          </p>
        ) : (
          <div className="backup__tiles" aria-hidden="true">
            <div className="backup__tile skeleton" />
            <div className="backup__tile skeleton" />
            <div className="backup__tile skeleton" />
          </div>
        )}
      </section>
    );
  }

  const c = status.counts;
  const st = status.storage;
  const h = headline(status);
  const connect = (
    <Connect
      status={status}
      busy={busy}
      signinUrl={signinUrl}
      onDrive={(args) =>
        void run("drive", () => api.backupConnectDrive(args), "Google Drive is connected.")
      }
      onFolder={(path) =>
        void run("folder", () => api.backupConnectFolder(path), "Backing up to that folder.")
      }
    />
  );
  const restoreBlock = status.configured && c.clipsTotal === 0 && (
    <div className="backup__restore">
      <div>
        <strong>Restore a library from this backup</strong>
        <p className="muted">
          Rebuilds this empty library from the backup: database, settings and LUTs, then the
          originals, newest first. If nothing is found, connect with the OAuth client that made the
          backup.
        </p>
      </div>
      <button
        disabled={busy != null}
        onClick={() =>
          void run("restore", async () => setRestore(await api.restoreFromBackup(true)))
        }
      >
        {busy === "restore" ? "Restoring…" : "Restore"}
      </button>
    </div>
  );
  const restored = restore && (
    <p className="callout callout--ok" role="status">
      Restored {plural(restore.clips, "clip")} from {restore.snapshot}:{" "}
      {plural(restore.originalsDownloaded, "original")} downloaded (
      {fmtBytes(restore.bytesDownloaded)}), {fmtCount(restore.originalsLeftInDrive)} left in the
      backup
      {restore.notInDrive.length > 0 && `, ${restore.notInDrive.length} not in the backup`}
      {restore.unknownIngested.length > 0 &&
        `, ${restore.unknownIngested.length} newer files imported`}
      .
    </p>
  );
  const errorBox = error && (
    <p className="callout callout--error" role="alert">
      {error}
    </p>
  );
  const toast = (
    <UndoBar
      last={done ? { text: done, auditId: null } : null}
      onUndo={() => {}}
      onDismiss={() => setDone(null)}
      error={null}
    />
  );

  if (mode === "setup") {
    return (
      <div className="backup backup--setup">
        {errorBox}
        {status.configured ? (
          <>
            <div className="backup__connected">
              <span className="backup__connected-icon">
                <Icon name="check" />
              </span>
              <div>
                <strong>
                  Connected to {status.remoteType === "drive" ? "Google Drive" : "a folder"}
                </strong>
                <span className="muted backup__remote">{status.remote}</span>
                <span className="muted">
                  {c.clipsTotal > 0 ? `${h.line} · ${queueLine(status)}` : h.line}
                </span>
              </div>
            </div>
            {restoreBlock}
            {restored}
            <details className="backup__disclosure">
              <summary>Use a different Google account or folder</summary>
              {connect}
            </details>
          </>
        ) : (
          connect
        )}
        {toast}
      </div>
    );
  }

  return (
    <section className="backup">
      <header className="backup__header">
        <div className="backup__header-text">
          <h2>Backup &amp; storage</h2>
          <p className="backup__headline">
            <Pill tone={h.tone}>{h.word}</Pill>
            <span>{h.line}</span>
          </p>
          {status.configured && (
            <p
              className="muted backup__remote"
              title={
                status.remoteType === "drive"
                  ? `OAuth client ${status.clientId} · scope ${status.scope}`
                  : undefined
              }
            >
              {remoteLabel(status)}
              {status.lastCycleAt != null && ` · last run ${fmtAgo(status.lastCycleAt)}`}
            </p>
          )}
        </div>
        {status.configured && (
          <button disabled={busy != null} onClick={backUpNow}>
            {busy === "now" ? "Starting…" : "Back up now"}
          </button>
        )}
      </header>

      {errorBox}
      <BackupAlerts
        alerts={status.alerts}
        action={(a) =>
          a.kind === "token_invalid" ? (
            <button onClick={openConnect}>Sign in again</button>
          ) : a.kind === "low_disk" ? (
            <button
              onClick={() =>
                storageRef.current?.scrollIntoView({ block: "start", behavior: "smooth" })
              }
            >
              Review storage
            </button>
          ) : a.kind === "unbacked_48h" || a.kind === "remote_unreachable" ? (
            <button disabled={busy != null} onClick={backUpNow}>
              {a.kind === "unbacked_48h" ? "Back up now" : "Try again"}
            </button>
          ) : null
        }
      />

      {!status.configured && (
        <div className="backup__empty">
          <span className="backup__empty-icon">
            <Icon name="cloud" size={22} />
          </span>
          <div>
            <strong>Backup isn&apos;t connected</strong>
            <p className="muted">
              Your originals are only on this computer. Connect Google Drive or a folder on another
              disk below: Dailies then copies every original and the whole library there, and checks
              each copy.
            </p>
          </div>
        </div>
      )}

      {!status.configured && (
        <section className="backup__section backup__section--first">{connect}</section>
      )}

      <div className="backup__tiles">
        {status.configured && (
          <>
            <Tile label="Backed up">
              <span className="backup__tile-value tabular">
                {fmtCount(c.clipsBackedUp)}
                <span className="backup__tile-unit"> of {plural(c.clipsTotal, "clip")}</span>
              </span>
              <Meter
                value={c.clipsBackedUp}
                max={c.clipsTotal}
                tone={c.clipsBackedUp >= c.clipsTotal ? "ok" : "accent"}
                label="Clips backed up"
              />
              <span className="backup__tile-sub tabular">
                {fmtCount(c.filesVerified)} of {plural(c.filesTotal, "file")} verified
              </span>
            </Tile>
            <Tile label="Queued">
              {c.filesPending > 0 ? (
                <span className="backup__tile-value tabular">
                  {fmtBytes(c.bytesPending)}
                  <span className="backup__tile-unit"> in {plural(c.filesPending, "file")}</span>
                </span>
              ) : (
                <span className="backup__tile-value backup__tile-value--quiet">
                  Nothing waiting
                </span>
              )}
              <span className="backup__tile-sub">
                {c.filesPending === 0
                  ? "Every file has been uploaded"
                  : [
                      fmtEta(status.etaS)
                        ? `About ${fmtEta(status.etaS)} left`
                        : "Time left is known after the first upload",
                      status.running ? (fmtSpeed(status.speedBps) ?? "uploading") : "not running",
                    ].join(" · ")}
              </span>
            </Tile>
            <Tile label="Failing">
              {c.filesFailing > 0 ? (
                <span className="backup__tile-value backup__tile-value--error tabular">
                  {plural(c.filesFailing, "file")}
                </span>
              ) : (
                <span className="backup__tile-value backup__tile-value--quiet">None</span>
              )}
              <span className="backup__tile-sub">
                {c.filesFailing > 0
                  ? `Retried automatically${status.lastError ? ` · ${status.lastError}` : ""}`
                  : (status.lastError ?? "No upload is failing")}
              </span>
            </Tile>
            <Tile label="Library snapshot">
              <span
                className={`backup__tile-value${status.lastSnapshotAt == null ? " backup__tile-value--quiet" : ""}`}
              >
                {status.lastSnapshotAt == null ? "Not yet" : fmtAgo(status.lastSnapshotAt)}
              </span>
              <span className="backup__tile-sub">
                {status.lastSnapshotAt == null
                  ? "The database, settings and LUTs go up with the next backup"
                  : `${fmtWhen(status.lastSnapshotAt)} · database, settings and LUTs`}
              </span>
            </Tile>
          </>
        )}
        {st && <SpaceTile plan={st} />}
        {st && (
          <Tile label="Free up space automatically">
            <span className="backup__tile-value">
              <Pill tone={st.enabled ? "accent" : "neutral"}>{st.enabled ? "On" : "Off"}</Pill>
            </span>
            <span className="backup__tile-sub">
              {st.evictedClips > 0
                ? `${plural(st.evictedClips, "original")} in the backup only · ${fmtBytes(st.evictedBytes)} freed`
                : "Every original is on this computer"}
            </span>
          </Tile>
        )}
      </div>

      {st && (
        <Storage
          ref={storageRef}
          plan={st}
          configured={status.configured}
          lastEvictionAt={status.lastEvictionAt}
          log={status.storageLog}
          busy={busy}
          run={run}
        />
      )}

      {restoreBlock}
      {restored}

      {status.configured ? (
        <details
          ref={connectRef}
          className="backup__disclosure"
          open={connectOpen}
          onToggle={(e) => setConnectOpen(e.currentTarget.open)}
        >
          <summary>
            Connection <span className="muted backup__remote">{remoteLabel(status)}</span>
          </summary>
          {status.remoteType === "drive" && (
            <dl className="backup__facts">
              <dt>OAuth client</dt>
              <dd>{status.clientId}</dd>
              <dt>Scope</dt>
              <dd>{status.scope}</dd>
            </dl>
          )}
          {connect}
        </details>
      ) : null}
      {toast}
    </section>
  );
}

function Tile({
  label,
  tone,
  children,
}: {
  label: string;
  tone?: "warn" | "error";
  children: ReactNode;
}) {
  return (
    <div className={`backup__tile${tone ? ` backup__tile--${tone}` : ""}`}>
      <span className="backup__tile-label">{label}</span>
      {children}
    </div>
  );
}

/** Free space on the library drive: the bar is the whole drive, the hatched end is the part
 * that must stay free; used space that reaches into it turns amber. */
function SpaceTile({ plan }: { plan: StoragePlan }) {
  const pct = (b: number) =>
    plan.totalBytes > 0 ? Math.min(100, Math.max(0, (b / plan.totalBytes) * 100)) : 0;
  const used = pct(plan.totalBytes - plan.freeBytes);
  const reserve = pct(plan.thresholdBytes);
  const over = Math.max(0, used - (100 - reserve));
  const short = plan.thresholdBytes - plan.freeBytes;
  return (
    <Tile label="Free on the library drive" tone={plan.belowThreshold ? "warn" : undefined}>
      <span className="backup__tile-value tabular">
        {fmtBytes(plan.freeBytes)}
        <span className="backup__tile-unit"> of {fmtBytes(plan.totalBytes)}</span>
      </span>
      <div
        className="backup__space"
        role="img"
        aria-label={`${fmtBytes(plan.freeBytes)} free of ${fmtBytes(plan.totalBytes)}; ${fmtBytes(plan.thresholdBytes)} should stay free`}
      >
        <div className="backup__space-used" style={{ width: `${used - over}%` }} />
        <div
          className="backup__space-reserve"
          style={{ width: `${reserve}%` }}
          title={`Keep ${fmtBytes(plan.thresholdBytes)} free`}
        />
        {over > 0 && (
          <div
            className="backup__space-over"
            style={{ left: `${100 - reserve}%`, width: `${over}%` }}
          />
        )}
      </div>
      <span className="backup__tile-sub">
        {plan.belowThreshold && short > 0
          ? `${fmtBytes(short)} under the ${fmtBytes(plan.thresholdBytes)} you want kept free`
          : `Keeps ${fmtBytes(plan.thresholdBytes)} free`}
      </span>
    </Tile>
  );
}

function ClipList({
  clips,
  total,
  limit = 10,
}: {
  clips: PlanClip[];
  /** How many there are in all, when the plan only carries the first ones. */
  total?: number;
  limit?: number;
}) {
  const [all, setAll] = useState(false);
  const shown = all ? clips : clips.slice(0, limit);
  const beyond = Math.max(total ?? 0, clips.length) - clips.length;
  return (
    <>
      <ol className="backup__clips">
        {shown.map((c, i) => (
          <li key={c.clipId}>
            <span className="backup__clips-n tabular">{i + 1}</span>
            <span className="backup__clips-name" title={c.name}>
              {c.name}
            </span>
            <span className="muted">{c.localDate ? fmtDateShort(c.localDate) : ""}</span>
            <span className="tabular backup__clips-size">{fmtBytes(c.bytes)}</span>
          </li>
        ))}
      </ol>
      {(clips.length > limit || beyond > 0) && (
        <p className="backup__clips-more muted">
          {clips.length > limit && (
            <button className="button--quiet" onClick={() => setAll(!all)}>
              {all ? "Show fewer" : `Show ${clips.length - limit} more`}
            </button>
          )}
          {beyond > 0 && <span>and {fmtCount(beyond)} more after these</span>}
        </p>
      )}
    </>
  );
}

/** The confirmation for turning eviction on (P9-T4): a modal that says what leaves this
 * computer now, with Cancel focused. Nothing is applied until the confirm button. */
function EvictionDialog({
  plan,
  busy,
  onConfirm,
  onCancel,
}: {
  plan: StoragePlan;
  busy: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const ref = useDialog<HTMLDivElement>(onCancel);
  const id = useId();
  const now = plan.belowThreshold && plan.wouldEvict.length > 0;
  const n = plan.wouldEvict.length;
  return (
    <div className="dialog-scrim" onMouseDown={onCancel}>
      <div
        ref={ref}
        className={`dialog backup__dialog${now ? " dialog--danger" : ""}`}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={`${id}-title`}
        aria-describedby={`${id}-lead`}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <h2 id={`${id}-title`}>Free up space automatically?</h2>
        <p id={`${id}-lead`} className="dialog__lead">
          {now
            ? `Turning this on removes ${plural(n, "original")} (${fmtBytes(plan.wouldFreeBytes)}) from this computer right away.`
            : plan.evictableClips === 0
              ? `Nothing is removed now: no original can be removed yet (${fmtBytes(plan.freeBytes)} free).`
              : `Nothing is removed now: ${fmtBytes(plan.freeBytes)} is free. When space runs low, the oldest backed-up originals go first.`}
        </p>
        {(now ? plan.wouldEvict : plan.next).length > 0 && (
          <div className="backup__dialog-list">
            <span className="backup__sublabel">{now ? "Removed now" : "Would go first"}</span>
            <ClipList clips={now ? plan.wouldEvict : plan.next} limit={now ? 200 : 5} />
          </div>
        )}
        <dl className="dialog__facts">
          <dt>Removed</dt>
          <dd>
            Only original files whose every file is verified in the backup, checked again just
            before. From then on, whenever free space drops below {fmtBytes(plan.thresholdBytes)}.
          </dd>
          <dt>Kept</dt>
          <dd>
            Proxies, audio, thumbnails and the library, so every clip still plays and searches.
            Never removed: clips you keep on this computer, starred clips, clips in a collection,
            clips still being processed.
          </dd>
          <dt>Get one back</dt>
          <dd>“Download original” on its clip page fetches it from the backup.</dd>
        </dl>
        <div className="dialog__actions">
          <button data-autofocus onClick={onCancel}>
            Cancel
          </button>
          <button
            className={now ? "button--danger-solid" : "button--primary"}
            disabled={busy}
            onClick={onConfirm}
          >
            {busy ? "Turning on…" : now ? `Turn on and remove ${plural(n, "original")}` : "Turn on"}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Settings → Storage (P9-T4): eviction is off by default (D22); turning it on shows what
 * would be removed first and asks for confirmation. */
function Storage({
  ref,
  plan,
  configured,
  lastEvictionAt,
  log,
  busy,
  run,
}: {
  ref: Ref<HTMLElement>;
  plan: StoragePlan;
  configured: boolean;
  lastEvictionAt: number | null;
  log: BackupStatus["storageLog"];
  busy: string | null;
  run: (label: string, f: () => Promise<unknown>, ok?: string) => Promise<void>;
}) {
  const [preview, setPreview] = useState<EvictionChange | null>(null);
  /** The checkbox is disabled while the preview loads, so the dialog can't hand focus back
   * to it by itself. */
  const toggle = useRef<HTMLInputElement>(null);
  const closePreview = () => {
    setPreview(null);
    requestAnimationFrame(() => toggle.current?.focus());
  };
  const [pct, setPct] = useState<string | null>(null);
  const [minGb, setMinGb] = useState<string | null>(null);
  const b = plan.blocked;
  const blocked: [number, string][] = (
    [
      [b.notBackedUp, "not fully backed up yet"],
      [b.pendingJobs, "still processing"],
      [b.outputsNotCurrent, "waiting for their proxy, audio or telemetry"],
      [b.pinned, "kept on this computer"],
      [b.starred, "starred"],
      [b.inCollection, "in a collection"],
      [b.recentlyDownloaded, "downloaded in the last 7 days"],
    ] as [number, string][]
  ).filter(([n]) => n > 0);

  const pctN = Number(pct ?? plan.minFreePercent);
  const gbN = Number(minGb ?? plan.minFreeBytes / 1e9);
  const valid =
    Number.isFinite(pctN) && pctN >= 0 && pctN <= 90 && Number.isFinite(gbN) && gbN >= 0;
  const dirty = pct != null || minGb != null;
  const effective = valid ? Math.max((pctN / 100) * plan.totalBytes, gbN * 1e9) : null;

  return (
    <section className="backup__section backup__storage" ref={ref}>
      <h3>Free up space</h3>
      <label className="settings__check backup__toggle">
        <input
          ref={toggle}
          type="checkbox"
          checked={plan.enabled}
          disabled={busy != null || (!configured && !plan.enabled)}
          onChange={(e) => {
            const on = e.target.checked;
            void run(
              "eviction",
              async () => {
                if (on) setPreview(await api.setEviction(true, false));
                else {
                  setPreview(null);
                  await api.setEviction(false);
                }
              },
              on ? undefined : "Automatic clean-up is off. Nothing more is removed.",
            );
          }}
        />
        <span>
          <b>Free up space automatically</b>
          <span className="muted">
            When free space drops below the limit, the oldest originals that are safely in the
            backup are removed from this computer, right after the backup copy is checked again.
            Everything still plays and searches from the proxy; an original comes back with
            “Download original” on its clip page. Off by default; turning it on shows what would go
            and asks first.
            {!configured && " Connect a backup first."}
          </span>
        </span>
      </label>

      {preview && !preview.applied && (
        <EvictionDialog
          plan={preview.plan}
          busy={busy != null}
          onCancel={closePreview}
          onConfirm={() =>
            void run(
              "eviction",
              async () => {
                await api.setEviction(true, true);
                setPreview(null);
              },
              "Automatic clean-up is on.",
            ).then(() => toggle.current?.focus())
          }
        />
      )}

      <form
        className="backup__threshold"
        onSubmit={(e) => {
          e.preventDefault();
          if (!valid || !dirty) return;
          void run(
            "threshold",
            async () => {
              await api.setEvictionThreshold(pctN, gbN * 1e9);
              setPct(null);
              setMinGb(null);
            },
            effective != null ? `Saved: keep ${fmtBytes(effective)} free.` : "Saved.",
          );
        }}
      >
        <span className="backup__sublabel">Limit</span>
        <div className="backup__threshold-row">
          <span>Keep at least</span>
          <label className="backup__number">
            <input
              type="number"
              min={0}
              max={90}
              step={1}
              aria-label="Percent of the drive to keep free"
              value={pct ?? String(plan.minFreePercent)}
              onChange={(e) => setPct(e.target.value)}
            />
            <span>%</span>
          </label>
          <span>of the drive or</span>
          <label className="backup__number">
            <input
              type="number"
              min={0}
              step={10}
              aria-label="Gigabytes to keep free"
              value={minGb ?? String(Math.round(plan.minFreeBytes / 1e9))}
              onChange={(e) => setMinGb(e.target.value)}
            />
            <span>GB</span>
          </label>
          <span>free, whichever is larger.</span>
          {dirty && (
            <>
              <button type="submit" className="button--primary" disabled={busy != null || !valid}>
                Save
              </button>
              <button
                type="button"
                className="button--quiet"
                onClick={() => {
                  setPct(null);
                  setMinGb(null);
                }}
              >
                Reset
              </button>
            </>
          )}
        </div>
        <span className={valid ? "muted" : "error"} role={valid ? undefined : "alert"}>
          {effective != null
            ? `On this ${fmtBytes(plan.totalBytes)} drive that is ${fmtBytes(effective)}${dirty ? " (not saved yet)" : ""}.`
            : "Enter a percentage from 0 to 90 and a size of 0 GB or more."}
        </span>
      </form>

      <div className="backup__next">
        <span className="backup__sublabel">
          {plan.enabled ? "Next to be removed" : "Would be removed first"}
        </span>
        {plan.next.length > 0 ? (
          <>
            <p className="muted">
              {plural(plan.evictableClips, "original")} ({fmtBytes(plan.evictableBytes)}) could be
              removed, oldest first
              {plan.belowThreshold &&
                (plan.enabled
                  ? `; ${fmtBytes(plan.wouldFreeBytes)} gets back above the limit`
                  : `; turning this on would free ${fmtBytes(plan.wouldFreeBytes)} now`)}
              .
            </p>
            <ClipList
              clips={plan.next}
              total={plan.evictableClips}
              limit={plan.enabled || plan.belowThreshold ? 10 : 5}
            />
          </>
        ) : (
          <p className="muted">
            {configured
              ? "No original can be removed yet: nothing is both fully backed up and free to go."
              : "Nothing is removed without a backup."}
          </p>
        )}
        {blocked.length > 0 && (
          <div className="backup__kept">
            <span className="muted">Always kept here:</span>
            <ul>
              {blocked.map(([n, why]) => (
                <li key={why}>
                  <b className="tabular">{fmtCount(n)}</b> {why}
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>

      <div className="backup__recent">
        <span className="backup__sublabel">Recent activity</span>
        {log.length > 0 ? (
          <ul className="backup__log">
            {log.map((r, i) => (
              <li key={i} className={`backup__log-row backup__log-row--${r.action}`}>
                <Icon name={r.action === "evict" ? "cloud" : "down"} />
                <span>{r.action === "evict" ? "Removed here" : "Downloaded"}</span>
                <span className="backup__clips-name" title={r.path}>
                  {r.path.split("/").pop()}
                </span>
                <span className="tabular backup__clips-size">{fmtBytes(r.size)}</span>
                <span className="muted backup__log-when" title={fmtWhen(r.at)}>
                  {fmtAgo(r.at)}
                </span>
              </li>
            ))}
          </ul>
        ) : (
          <p className="muted">No original has been removed or downloaded yet.</p>
        )}
        <p className="muted backup__foot">
          Last clean-up pass: {lastEvictionAt == null ? "never" : fmtWhen(lastEvictionAt)}
        </p>
      </div>
    </section>
  );
}

/** Connecting Google Drive (the user signs in to Google in their own browser; Dailies only
 * waits for the result) or a folder. */
function Connect({
  status,
  busy,
  signinUrl,
  onDrive,
  onFolder,
}: {
  status: BackupStatus;
  busy: string | null;
  signinUrl: string | null;
  onDrive: (a: {
    clientId: string | null;
    clientSecret: string | null;
    fullDriveScope: boolean;
    confirmClientSwitch: boolean;
  }) => void;
  onFolder: (path: string) => void;
}) {
  const [clientId, setClientId] = useState("");
  const [clientSecret, setClientSecret] = useState("");
  const [shared, setShared] = useState(false);
  const [fullScope, setFullScope] = useState(false);
  const [confirmSwitch, setConfirmSwitch] = useState(false);
  const [folder, setFolder] = useState("");
  const [copied, setCopied] = useState(false);
  const id = useId();
  const waiting = busy === "drive";

  return (
    <div className="backup__connect">
      <form
        className="backup__connect-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (busy != null || (!shared && (!clientId || !clientSecret))) return;
          onDrive({
            clientId: shared ? null : clientId.trim(),
            clientSecret: shared ? null : clientSecret.trim(),
            fullDriveScope: fullScope,
            confirmClientSwitch: confirmSwitch,
          });
        }}
      >
        <h3>{status.configured ? "Reconnect Google Drive" : "Connect Google Drive"}</h3>
        <p className="muted">
          Dailies uses your own Google Cloud OAuth client (type “Desktop app”, consent screen
          published to “In production”, scope drive.file); the steps are in docs/google-drive.md.
          The client is chosen once: a backup made with one client can&apos;t be seen with another.
        </p>
        <div className="backup__fields">
          <label htmlFor={`${id}-cid`}>Client ID</label>
          <input
            id={`${id}-cid`}
            type="text"
            placeholder="….apps.googleusercontent.com"
            autoComplete="off"
            spellCheck={false}
            value={clientId}
            disabled={shared || waiting}
            onChange={(e) => setClientId(e.target.value)}
          />
          <label htmlFor={`${id}-secret`}>Client secret</label>
          <input
            id={`${id}-secret`}
            type="password"
            autoComplete="off"
            value={clientSecret}
            disabled={shared || waiting}
            onChange={(e) => setClientSecret(e.target.value)}
          />
        </div>
        <div className="backup__options">
          <label className="settings__check">
            <input
              type="checkbox"
              checked={shared}
              disabled={waiting}
              onChange={(e) => setShared(e.target.checked)}
            />
            <span>
              <span>Use rclone&apos;s shared client instead</span>
              <span className="muted">No setup, but heavily rate-limited by Google.</span>
            </span>
          </label>
          <label className="settings__check">
            <input
              type="checkbox"
              checked={fullScope}
              disabled={waiting}
              onChange={(e) => setFullScope(e.target.checked)}
            />
            <span>
              <span>Full Drive scope</span>
              <span className="muted">
                Lets Dailies see all of your Drive rather than only the files it creates. Leave off
                unless you need it.
              </span>
            </span>
          </label>
          <label className="settings__check">
            <input
              type="checkbox"
              checked={confirmSwitch}
              disabled={waiting}
              onChange={(e) => setConfirmSwitch(e.target.checked)}
            />
            <span>
              <span>I&apos;m switching to another client on purpose</span>
              <span className="muted">
                Needed when a backup already exists: the files made with the old client stay
                invisible to the new one.
              </span>
            </span>
          </label>
        </div>
        {waiting ? (
          <div className="backup__handoff" role="status">
            <span className="backup__handoff-icon">
              <Icon name="browser" size={20} />
            </span>
            <div>
              <strong>Finish signing in in your browser</strong>
              <span className="muted">
                Google&apos;s sign-in page opened in your browser. You sign in there yourself;
                Dailies never sees your password and waits here until Google sends you back.
              </span>
              {signinUrl && (
                <span className="backup__handoff-link">
                  <span className="muted">No browser window? Open this link yourself:</span>
                  <code>{signinUrl}</code>
                  <button
                    type="button"
                    onClick={() =>
                      void navigator.clipboard
                        ?.writeText(signinUrl)
                        .then(() => setCopied(true))
                        .catch(() => {})
                    }
                  >
                    {copied ? "Copied" : "Copy link"}
                  </button>
                </span>
              )}
            </div>
          </div>
        ) : (
          <div className="backup__connect-actions">
            <button
              type="submit"
              className="button--primary"
              disabled={busy != null || (!shared && (!clientId || !clientSecret))}
            >
              Connect Google Drive
            </button>
            <span className="muted">
              Opens Google&apos;s sign-in in your browser; you sign in there yourself.
            </span>
          </div>
        )}
      </form>

      <form
        className="backup__connect-form backup__connect-form--folder"
        onSubmit={(e) => {
          e.preventDefault();
          if (busy == null && folder.trim()) onFolder(folder);
        }}
      >
        <h3>Or back up to a folder</h3>
        <p className="muted">An external disk or a NAS share. No account needed.</p>
        <div className="backup__fields">
          <label htmlFor={`${id}-folder`}>Folder</label>
          <div className="backup__field-row">
            <input
              id={`${id}-folder`}
              type="text"
              placeholder="E:\DailiesBackup"
              spellCheck={false}
              value={folder}
              onChange={(e) => setFolder(e.target.value)}
            />
            <button type="submit" disabled={busy != null || !folder.trim()}>
              {busy === "folder" ? "Connecting…" : "Use this folder"}
            </button>
          </div>
        </div>
      </form>
    </div>
  );
}
