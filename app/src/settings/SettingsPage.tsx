// Settings (P10): one page with a section list on the left. General (library folder, start
// on login, setup again), Models (downloads, P10-T1), Looks & LUTs, Backup & storage (the
// P9 Backup panel, moved here from Status), Processing ("Reprocess library", P10-T3),
// Import (optional card cleanup, P10-T6), Maintenance (integrity check, diagnostics bundle,
// logs; P10-T5) and About. Layout and states: phase-3-ui-notes.md, "Settings".
import "./Settings.css";
import { useCallback, useEffect, useId, useState, type ReactNode } from "react";
import { api } from "../api";
import { fmtBytes, fmtCount, fmtWhen, plural } from "../format";
import { useDialog } from "../people/useDialog";
import { Backup } from "../status/Backup";
import { ModelManager } from "./ModelManager";
import {
  settingsApi,
  type AppInfo,
  type CardCleanupOffer,
  type CleanupReport,
  type IntegrityReport,
  type KnownCard,
  type LutImport,
  type ReprocessReport,
  type SetupState,
  type StageInfo,
} from "./settingsApi";
import { Icon, Meter, Pill } from "./ui";

export type SettingsSection =
  "general" | "models" | "looks" | "backup" | "processing" | "import" | "maintenance" | "about";

const SECTIONS: [SettingsSection, string][] = [
  ["general", "General"],
  ["models", "Models"],
  ["looks", "Looks & LUTs"],
  ["backup", "Backup & storage"],
  ["processing", "Processing"],
  ["import", "Import"],
  ["maintenance", "Maintenance"],
  ["about", "About"],
];

/** Backup alert kinds that are a heads-up, not a broken backup (as in status/Backup.tsx). */
const BACKUP_WARN = new Set(["low_disk", "unbacked_48h"]);

export function SettingsPage({
  section,
  onSection,
  onRunSetup,
}: {
  section: SettingsSection;
  onSection: (s: SettingsSection) => void;
  onRunSetup: () => void;
}) {
  const [setup, setSetup] = useState<SetupState | null>(null);
  /** A dot on "Backup & storage" while the backup has an alert, whatever section is open. */
  const [backupAlert, setBackupAlert] = useState<"warn" | "error" | null>(null);
  const reload = useCallback(async () => setSetup(await settingsApi.setupState()), []);
  useEffect(() => {
    void (async () => {
      await Promise.resolve();
      await reload();
    })();
  }, [reload]);
  useEffect(() => {
    const load = async () => {
      const b = await api.backupStatus().catch(() => null);
      const kinds = b?.alerts.map((a) => a.kind) ?? [];
      setBackupAlert(
        kinds.some((k) => !BACKUP_WARN.has(k)) ? "error" : kinds.length > 0 ? "warn" : null,
      );
    };
    void load();
    const t = setInterval(() => void load(), 15000);
    return () => clearInterval(t);
  }, []);

  return (
    <div className="settings">
      <nav className="settings__nav" aria-label="Settings sections">
        <h1>Settings</h1>
        {SECTIONS.map(([id, label]) => (
          <button
            key={id}
            className="settings__navitem"
            aria-current={section === id ? "page" : undefined}
            onClick={() => onSection(id)}
          >
            {label}
            {id === "backup" && backupAlert && (
              <span
                className={`settings__navdot settings__navdot--${backupAlert}`}
                role="img"
                aria-label={
                  backupAlert === "error" ? "Backup needs attention" : "Backup has a notice"
                }
              />
            )}
          </button>
        ))}
      </nav>
      <div className="settings__body">
        {section === "general" && (
          <General setup={setup} onChanged={reload} onRunSetup={onRunSetup} />
        )}
        {section === "models" && <Models />}
        {section === "looks" && <Looks setup={setup} onChanged={reload} />}
        {section === "backup" && <Backup />}
        {section === "processing" && <Processing />}
        {section === "import" && <ImportSettings />}
        {section === "maintenance" && <Maintenance setup={setup} />}
        {section === "about" && <About setup={setup} />}
      </div>
    </div>
  );
}

function Head({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <header className="settings__head">
      <h2>{title}</h2>
      {children && <p className="muted">{children}</p>}
    </header>
  );
}

/** One setting: a title, what it does, and its controls. */
function Card({
  title,
  hint,
  children,
}: {
  title?: string;
  hint?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <div className="settings__card">
      {title && <h3 className="settings__card-title">{title}</h3>}
      {hint && <p className="muted settings__hint">{hint}</p>}
      {children}
    </div>
  );
}

/** A path the user may want to copy, with what can be done with it. */
function PathWell({ path, children }: { path: string | null | undefined; children?: ReactNode }) {
  return (
    <div className="settings__path">
      <code>{path ?? "…"}</code>
      {children}
    </div>
  );
}

function General({
  setup,
  onChanged,
  onRunSetup,
}: {
  setup: SetupState | null;
  onChanged: () => Promise<void>;
  onRunSetup: () => void;
}) {
  const [autostart, setAutostart] = useState<boolean | null>(null);
  const [path, setPath] = useState("");
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const id = useId();
  useEffect(() => {
    void (async () => setAutostart(await api.startOnLogin()))();
  }, []);
  return (
    <section>
      <Head title="General" />
      <Card title="Library folder" hint="Originals, proxies, the database and models live here.">
        <PathWell path={setup?.libraryRoot}>
          <button className="button--quiet" onClick={() => void settingsApi.openFolder("library")}>
            Open folder
          </button>
        </PathWell>
        <form
          className="settings__form"
          onSubmit={async (e) => {
            e.preventDefault();
            if (!path.trim()) return;
            setBusy(true);
            setError(null);
            setMsg(null);
            try {
              const p = await settingsApi.setLibraryRoot(path.trim());
              setMsg(`Dailies now uses ${p}.`);
              setPath("");
              await onChanged();
            } catch (err) {
              setError(String(err));
            } finally {
              setBusy(false);
            }
          }}
        >
          <label htmlFor={`${id}-lib`}>Use another folder</label>
          <div className="settings__inputrow">
            <input
              id={`${id}-lib`}
              type="text"
              placeholder="D:\DailiesLibrary"
              spellCheck={false}
              value={path}
              onChange={(e) => setPath(e.target.value)}
            />
            <button type="submit" disabled={busy || !path.trim()}>
              {busy ? "Switching…" : "Use this folder"}
            </button>
          </div>
          <span className="muted settings__hint">
            Opens the library in that folder, or starts a new one there. Nothing is moved or
            deleted; processing restarts.
          </span>
        </form>
        {msg && (
          <p className="callout callout--ok" role="status">
            {msg}
          </p>
        )}
        {error && (
          <p className="callout callout--error" role="alert">
            {error}
          </p>
        )}
      </Card>
      <Card>
        <label className="settings__check">
          <input
            type="checkbox"
            checked={autostart ?? false}
            disabled={autostart == null}
            onChange={async (e) => setAutostart(await api.startOnLogin(e.target.checked))}
          />
          <span>
            <b>Start on login</b>
            <span className="muted">
              Dailies starts hidden in the tray, so cards import and footage is processed without
              opening the window.
            </span>
          </span>
        </label>
      </Card>
      <Card>
        <div className="settings__split">
          <div>
            <h3 className="settings__card-title">First-run setup</h3>
            <p className="muted settings__hint">
              Library folder, LUTs, models, backup, your voice and start on login, step by step.
            </p>
          </div>
          <button onClick={onRunSetup}>Run setup again</button>
        </div>
      </Card>
    </section>
  );
}

function Models() {
  const [busy, setBusy] = useState(false);
  const [restarted, setRestarted] = useState(false);
  return (
    <section>
      <Head title="Models">
        Everything runs on this computer. Each feature switches on once its models are installed;
        downloads continue in the background and resume where they stopped.
      </Head>
      <ModelManager onBusyChange={setBusy} />
      <Card>
        <div className="settings__split">
          <div>
            <h3 className="settings__card-title">Use new models now</h3>
            <p className="muted settings__hint" role="status">
              {restarted
                ? "Restarted: new models are in use, and clips are processed with them."
                : "Restarts processing (a few seconds) so newly installed models are picked up."}
            </p>
          </div>
          <button
            disabled={busy}
            title={busy ? "Available when the downloads have finished" : undefined}
            onClick={async () => {
              await settingsApi.restartService();
              setRestarted(true);
            }}
          >
            Use new models now
          </button>
        </div>
      </Card>
    </section>
  );
}

/** "D-Log ready" / "D-Log2: no LUT yet". Also in the first-run wizard. */
export function LutStatus({ setup }: { setup: SetupState | null }) {
  if (!setup) return <p className="muted">…</p>;
  return (
    <ul className="settings__chips" aria-label="LUT status">
      {(
        [
          ["dlog", "D-Log"],
          ["dlog2", "D-Log2"],
        ] as const
      ).map(([id, label]) => {
        const ready = setup.profilesWithLut.includes(id);
        return (
          <li key={id}>
            <Pill tone={ready ? "ok" : "warn"}>
              {label}: {ready ? "ready" : "no LUT yet"}
            </Pill>
          </li>
        );
      })}
      <li className="muted">{plural(setup.luts, "LUT file")} in the library</li>
    </ul>
  );
}

export function LutImporter({ onImported }: { onImported?: (r: LutImport) => void }) {
  const [path, setPath] = useState("");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<LutImport | null>(null);
  const [error, setError] = useState<string | null>(null);
  const id = useId();
  return (
    <div className="settings__form">
      <form
        className="settings__form"
        onSubmit={async (e) => {
          e.preventDefault();
          if (!path.trim()) return;
          setError(null);
          setBusy(true);
          try {
            const r = await settingsApi.importLuts(path.trim());
            setResult(r);
            onImported?.(r);
          } catch (err) {
            setError(String(err));
          } finally {
            setBusy(false);
          }
        }}
      >
        <label htmlFor={`${id}-luts`}>Folder with the unzipped LUT files</label>
        <div className="settings__inputrow">
          <input
            id={`${id}-luts`}
            type="text"
            placeholder="C:\Users\you\Downloads\DJI LUTs"
            spellCheck={false}
            value={path}
            onChange={(e) => setPath(e.target.value)}
          />
          <button type="submit" disabled={busy || !path.trim()}>
            {busy ? "Importing…" : "Import LUTs"}
          </button>
        </div>
        <span className="muted settings__hint">
          Subfolders are searched too. Files are checked and copied; nothing here is overwritten.
        </span>
      </form>
      {error && (
        <p className="callout callout--error" role="alert">
          {error}
        </p>
      )}
      {result && (
        <p
          className={`callout ${result.imported.length > 0 ? "callout--ok" : "callout--warn"}`}
          role="status"
        >
          {plural(result.imported.length, "LUT")} imported
          {result.already.length > 0 && `, ${result.already.length} already here`}
          {result.skipped.length > 0 &&
            `, ${result.skipped.length} skipped (${result.skipped.map(([n, why]) => `${n}: ${why}`).join("; ")})`}
          .
        </p>
      )}
    </div>
  );
}

function Looks({ setup, onChanged }: { setup: SetupState | null; onChanged: () => Promise<void> }) {
  return (
    <section>
      <Head title="Looks & LUTs">
        D-Log and D-Log2 footage is shown through DJI&apos;s official Rec.709 LUTs. Download them
        from DJI (the Osmo Pocket 4 Pro download page, “D-Log / D-Log2 to Rec.709 LUT”) and import
        the folder here; Dailies picks the right one for each profile.
      </Head>
      <Card title="Installed">
        <LutStatus setup={setup} />
        <div>
          <button className="button--quiet" onClick={() => void settingsApi.openFolder("luts")}>
            Open LUT folder
          </button>
        </div>
      </Card>
      <Card title="Import LUTs">
        <LutImporter onImported={() => void onChanged()} />
      </Card>
    </section>
  );
}

/** Asking before a whole-library reprocess: not destructive (results stay until replaced),
 * but hours of work, so it says how much and what follows. */
function ReprocessDialog({
  stage,
  busy,
  onConfirm,
  onCancel,
}: {
  stage: StageInfo;
  busy: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const ref = useDialog<HTMLDivElement>(onCancel);
  const id = useId();
  return (
    <div className="dialog-scrim" onMouseDown={onCancel}>
      <div
        ref={ref}
        className="dialog settings__dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby={`${id}-title`}
        aria-describedby={`${id}-what`}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <h2 id={`${id}-title`}>Reprocess {stage.label.toLowerCase()} for every clip?</h2>
        <p id={`${id}-what`} className="dialog__lead">
          {plural(stage.current + stage.outdated, "clip")} run again in the background, after any
          new footage.
        </p>
        <dl className="dialog__facts">
          {stage.dependents.length > 0 && (
            <>
              <dt>Then</dt>
              <dd>These stages run again too: {stage.dependents.join(", ")}.</dd>
            </>
          )}
          <dt>Meanwhile</dt>
          <dd>Each clip keeps its current result until its new one is ready.</dd>
          <dt>Downloads</dt>
          <dd>None: this stage works from proxies and kept audio.</dd>
        </dl>
        <div className="dialog__actions">
          <button onClick={onCancel}>Cancel</button>
          <button data-autofocus className="button--primary" disabled={busy} onClick={onConfirm}>
            {busy ? "Queuing…" : "Reprocess"}
          </button>
        </div>
      </div>
    </div>
  );
}

function Processing() {
  const [stages, setStages] = useState<StageInfo[] | null>(null);
  const [confirm, setConfirm] = useState<StageInfo | null>(null);
  const [busy, setBusy] = useState(false);
  const [done, setDone] = useState<ReprocessReport | null>(null);
  const [error, setError] = useState<string | null>(null);
  const refresh = useCallback(async () => {
    try {
      setStages(await settingsApi.reprocessStages());
    } catch (e) {
      setError(String(e));
    }
  }, []);
  useEffect(() => {
    void (async () => {
      await Promise.resolve();
      await refresh();
    })();
    const t = setInterval(() => void refresh(), 5000);
    return () => clearInterval(t);
  }, [refresh]);
  return (
    <section>
      <Head title="Processing">
        After a model upgrade, run a stage again over the whole library. It works in the background,
        after new footage; each clip keeps its current result until the new one is ready. Only
        stages that work from proxies and kept audio can be re-run, so nothing is downloaded from
        the backup.
      </Head>
      {error && (
        <p className="callout callout--error" role="alert">
          {error}
        </p>
      )}
      {done && (
        <p className="callout callout--ok" role="status">
          Queued {plural(done.jobsCreated, "clip")} for {done.stage}
          {done.dependents.length > 0 && `; then ${done.dependents.join(", ")}`}.
        </p>
      )}
      {!stages && !error && <div className="settings__card settings__card--loading skeleton" />}
      {stages && (
        <table className="settings__table settings__stages">
          <thead>
            <tr>
              <th>Stage</th>
              <th>Clips</th>
              <th>
                <span className="visually-hidden">Reprocess</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {stages.map((s) => {
              const waiting = s.queued + s.running;
              const settled = waiting === 0 && s.failed === 0 && s.outdated === 0;
              return (
                <tr key={s.stage}>
                  <td>
                    <b title={`Stage “${s.stage}”, version ${s.version}`}>{s.label}</b>
                    {s.generation > 0 && (
                      <div className="muted settings__small">
                        Reprocessed {s.generation === 1 ? "once" : `${s.generation} times`}
                      </div>
                    )}
                  </td>
                  <td>
                    <span className="settings__stage-state">
                      <span
                        className={
                          settled ? "settings__stage-ok" : "settings__stage-ok settings__stage-busy"
                        }
                      >
                        {settled && <Icon name="check" size={14} />}
                        <span className="tabular">{fmtCount(s.current)} up to date</span>
                      </span>
                      {s.outdated > 0 && (
                        <span className="settings__tag tabular">
                          {fmtCount(s.outdated)} from an older version
                        </span>
                      )}
                      {waiting > 0 && (
                        <span className="settings__tag settings__tag--accent tabular">
                          {fmtCount(waiting)} waiting
                        </span>
                      )}
                      {s.failed > 0 && (
                        <span className="settings__tag settings__tag--error tabular">
                          {fmtCount(s.failed)} failed
                        </span>
                      )}
                    </span>
                  </td>
                  <td className="settings__stage-action">
                    {s.reprocessable ? (
                      <button onClick={() => setConfirm(s)}>Reprocess…</button>
                    ) : (
                      <span
                        className="muted settings__small"
                        title="This stage reads the original file, which may only be in the backup, so it can't be re-run over the whole library"
                      >
                        Made from the originals
                      </span>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}
      {confirm && (
        <ReprocessDialog
          stage={confirm}
          busy={busy}
          onCancel={() => setConfirm(null)}
          onConfirm={async () => {
            setError(null);
            setBusy(true);
            try {
              setDone(await settingsApi.reprocessStage(confirm.stage));
            } catch (e) {
              setError(String(e));
            }
            setBusy(false);
            setConfirm(null);
            await refresh();
          }}
        />
      )}
    </section>
  );
}

/** The last step before a card's files are deleted (P10-T6). The service issued a one-time
 * token for exactly this card and plan; the confirm button stays disabled until the card's
 * name is typed, and sends the token with what was typed. Cancel has the focus. */
function ClearCardDialog({
  offer,
  typed,
  onTyped,
  busy,
  onConfirm,
  onCancel,
}: {
  offer: CardCleanupOffer;
  typed: string;
  onTyped: (v: string) => void;
  busy: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const ref = useDialog<HTMLDivElement>(onCancel);
  const id = useId();
  const plan = offer.plan;
  const matches = typed.trim() === offer.confirmText;
  return (
    <div className="dialog-scrim" onMouseDown={onCancel}>
      <div
        ref={ref}
        className="dialog dialog--danger settings__dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={`${id}-title`}
        aria-describedby={`${id}-what`}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <h2 id={`${id}-title`}>Clear {offer.confirmText}?</h2>
        <p id={`${id}-what`} className="dialog__lead">
          This deletes {plural(plan.files.length, "file")} ({fmtBytes(plan.bytes)}) from the card at{" "}
          <code>{plan.root}</code>. It can&apos;t be undone on the card.
        </p>
        <dl className="dialog__facts">
          <dt>Checked</dt>
          <dd>
            {plan.clips === 1 ? "The 1 clip" : `All ${fmtCount(plan.clips)} clips`} on it{" "}
            {plan.clips === 1 ? "is" : "are"} verified on this computer and in the backup, just now.
          </dd>
          <dt>Deleted</dt>
          <dd>The clip files on the card. Your library and the backup are not touched.</dd>
          <dt>Left alone</dt>
          <dd>
            {plan.leftAlone > 0
              ? `${plural(plan.leftAlone, "other file")} on the card. The card is not formatted.`
              : "Everything else on the card. The card is not formatted."}
          </dd>
          {offer.expiresAt != null && (
            <>
              <dt>Valid until</dt>
              <dd>{fmtWhen(offer.expiresAt)}. After that, check the card again.</dd>
            </>
          )}
        </dl>
        <label className="settings__typed" htmlFor={`${id}-typed`}>
          <span>
            Type <b>{offer.confirmText}</b> to confirm
          </span>
          <input
            id={`${id}-typed`}
            type="text"
            autoComplete="off"
            spellCheck={false}
            value={typed}
            aria-invalid={typed.length > 0 && !matches}
            onChange={(e) => onTyped(e.target.value)}
          />
        </label>
        <div className="dialog__actions">
          <button data-autofocus onClick={onCancel}>
            Cancel
          </button>
          <button className="button--danger-solid" disabled={busy || !matches} onClick={onConfirm}>
            {busy ? "Clearing…" : `Delete ${plural(plan.files.length, "file")} from the card`}
          </button>
        </div>
      </div>
    </div>
  );
}

function ImportSettings() {
  const [on, setOn] = useState<boolean | null>(null);
  const [cards, setCards] = useState<KnownCard[]>([]);
  const [root, setRoot] = useState("");
  const [offer, setOffer] = useState<CardCleanupOffer | null>(null);
  const [typed, setTyped] = useState("");
  const [busy, setBusy] = useState(false);
  const [report, setReport] = useState<CleanupReport | null>(null);
  const [error, setError] = useState<string | null>(null);
  const id = useId();
  useEffect(() => {
    void (async () => {
      setOn(await settingsApi.cardCleanupSetting());
      setCards(await settingsApi.cardCleanupCards());
    })();
  }, []);
  const check = async (r: string) => {
    setBusy(true);
    setError(null);
    setOffer(null);
    setReport(null);
    setTyped("");
    try {
      setOffer(await settingsApi.cardCleanupCheck(r));
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section>
      <Head title="Import" />
      <Card>
        <label className="settings__check">
          <input
            type="checkbox"
            checked={on ?? false}
            disabled={on == null}
            onChange={async (e) => setOn(await settingsApi.cardCleanupSetting(e.target.checked))}
          />
          <span>
            <b>Offer to clear cards once they are safe</b>
            <span className="muted">
              Off by default. When on, a card can be cleared here once every clip on it is verified
              on this computer and in the backup, checked again at that moment. Only the clip files
              are removed; the card is not formatted. Nothing is ever cleared without you asking and
              typing the card&apos;s name.
            </span>
          </span>
        </label>
      </Card>
      {on && (
        <Card
          title="Clear a card"
          hint="Checking a card changes nothing: it only tells you whether the card could be cleared."
        >
          {cards.length > 0 && (
            <ul className="settings__cards">
              {cards.map((c) => (
                <li key={c.cardId}>
                  <span className="settings__cards-icon">
                    <Icon name="card" />
                  </span>
                  <div className="settings__cards-text">
                    <b>{c.label ?? "Card"}</b>
                    <span className="muted">
                      {plural(c.clips, "clip")} in the library
                      {c.lastRoot && (
                        <>
                          {" "}
                          · last imported from <code>{c.lastRoot}</code>
                        </>
                      )}
                    </span>
                  </div>
                  {c.mounted && c.lastRoot ? (
                    <button disabled={busy} onClick={() => void check(c.lastRoot!)}>
                      Check this card
                    </button>
                  ) : (
                    <span className="muted settings__small">Not connected</span>
                  )}
                </li>
              ))}
            </ul>
          )}
          <form
            className="settings__form"
            onSubmit={(e) => {
              e.preventDefault();
              if (root.trim()) void check(root.trim());
            }}
          >
            <label htmlFor={`${id}-root`}>
              {cards.length > 0 ? "Or check a card by its drive or folder" : "Card drive or folder"}
            </label>
            <div className="settings__inputrow settings__inputrow--short">
              <input
                id={`${id}-root`}
                type="text"
                placeholder="F:\"
                spellCheck={false}
                value={root}
                onChange={(e) => setRoot(e.target.value)}
              />
              <button type="submit" disabled={busy || !root.trim()}>
                Check
              </button>
            </div>
          </form>
          {busy && !offer && (
            <p className="muted" role="status">
              Checking every file here and in the backup…
            </p>
          )}
          {error && (
            <p className="callout callout--error" role="alert">
              {error}
            </p>
          )}
          {offer && !offer.ok && (
            <div className="callout callout--warn settings__blockers" role="status">
              <b>
                <Icon name="warn" /> {offer.confirmText || "This card"} can&apos;t be cleared yet
              </b>
              <span className="muted">Nothing was changed. What is in the way:</span>
              <ul>
                {offer.plan.blockers.slice(0, 8).map((b) => (
                  <li key={b}>{b}</li>
                ))}
              </ul>
              {offer.plan.blockers.length > 8 && (
                <span className="muted">and {offer.plan.blockers.length - 8} more</span>
              )}
            </div>
          )}
          {offer?.ok && offer.confirmToken && (
            <ClearCardDialog
              offer={offer}
              typed={typed}
              onTyped={setTyped}
              busy={busy}
              onCancel={() => setOffer(null)}
              onConfirm={async () => {
                setBusy(true);
                setError(null);
                try {
                  setReport(await settingsApi.cardCleanupClear(offer.confirmToken!, typed));
                  setOffer(null);
                } catch (e) {
                  setError(String(e));
                  setOffer(null);
                } finally {
                  setBusy(false);
                }
              }}
            />
          )}
          {report && (
            <p className="callout callout--ok" role="status">
              Cleared {plural(report.deleted, "file")} ({fmtBytes(report.bytes)}) from the card.
              {report.skipped.length > 0 && ` Skipped: ${report.skipped.join(", ")}.`}
            </p>
          )}
        </Card>
      )}
    </section>
  );
}

function Maintenance({ setup }: { setup: SetupState | null }) {
  const [report, setReport] = useState<IntegrityReport | null>(null);
  const [progress, setProgress] = useState<{ done: number; total: number } | null>(null);
  const [running, setRunning] = useState<"quick" | "full" | null>(null);
  const [bundle, setBundle] = useState<{ path: string; bytes: number } | null>(null);
  const [exporting, setExporting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    void (async () => setReport(await settingsApi.integrityLast()))();
    const un = settingsApi.onIntegrityProgress(setProgress);
    return () => void un.then((f) => f());
  }, []);
  const run = async (full: boolean) => {
    setRunning(full ? "full" : "quick");
    setError(null);
    setProgress(null);
    try {
      setReport(await settingsApi.integrityCheck(full));
    } catch (e) {
      setError(String(e));
    } finally {
      setRunning(null);
    }
  };
  const problems = report ? [...report.cardFileIssues, ...report.derivedMissing] : [];
  return (
    <section>
      <Head title="Maintenance" />
      <Card
        title="Library check"
        hint="Checks the database, that every original and proxy is where the library expects it, and lists files nothing refers to. The full check also re-reads every original and compares it with the checksum taken from the card, which takes a while. Nothing is changed or deleted."
      >
        <div className="settings__actions">
          <button disabled={running != null} onClick={() => void run(false)}>
            Quick check
          </button>
          <button disabled={running != null} onClick={() => void run(true)}>
            Full check
          </button>
        </div>
        {running && (
          <div className="settings__progress" role="status">
            <span className="tabular">
              {running === "full" ? "Re-reading every original" : "Checking"}
              {progress
                ? ` · ${fmtCount(progress.done)} of ${plural(progress.total, "file")}`
                : "…"}
            </span>
            {progress ? (
              <Meter
                value={progress.done}
                max={Math.max(progress.total, 1)}
                label="Library check"
              />
            ) : (
              <div className="meter meter--busy" aria-hidden="true">
                <div className="meter__fill" />
              </div>
            )}
          </div>
        )}
        {report && !running && (
          <div
            className={`callout settings__report ${report.ok ? "callout--ok" : "callout--warn"}`}
            role="status"
          >
            <b className={report.ok ? "settings__report-ok" : "settings__report-bad"}>
              <Icon name={report.ok ? "check" : "warn"} />{" "}
              {report.ok ? "No problems found" : `${plural(problems.length, "problem")} found`}
            </b>
            <span className="muted">
              {report.full ? "Full" : "Quick"} check · {fmtWhen(report.startedAt)} ·{" "}
              {plural(report.filesChecked, "file")}
              {report.full && `, ${fmtBytes(report.bytesHashed)} re-read`} · database{" "}
              {report.dbCheck.join(", ")} · vectors {report.vectorsCheck.join(", ")}
              {report.foreignKeyViolations > 0 && ` · ${report.foreignKeyViolations} broken links`}
            </span>
            {problems.length > 0 && (
              <ul className="settings__problems">
                {problems.slice(0, 20).map((i) => (
                  <li key={`${i.fileId}-${i.problem}`}>
                    <code>{i.path}</code> {i.problem}
                  </li>
                ))}
                {problems.length > 20 && <li className="muted">and {problems.length - 20} more</li>}
              </ul>
            )}
            {report.orphans.length > 0 && (
              <span className="muted">
                {plural(report.orphans.length, "file")} in the library folder that nothing refers to
                ({fmtBytes(report.orphanBytes)}), e.g.{" "}
                <code>{report.orphans.slice(0, 3).join(", ")}</code>
              </span>
            )}
          </div>
        )}
        {error && (
          <p className="callout callout--error" role="alert">
            {error}
          </p>
        )}
      </Card>
      <Card
        title="Diagnostics"
        hint="A zip of logs, crash reports, versions and database statistics to attach to a bug report. Passwords, tokens and Drive keys are removed; it contains no footage, faces, transcripts or names."
      >
        <div className="settings__actions">
          <button
            disabled={exporting}
            onClick={async () => {
              setError(null);
              setExporting(true);
              try {
                setBundle(await settingsApi.exportDiagnostics());
              } catch (e) {
                setError(String(e));
              } finally {
                setExporting(false);
              }
            }}
          >
            {exporting ? "Exporting…" : "Export diagnostics"}
          </button>
        </div>
        {bundle && (
          <div role="status" className="settings__form">
            <span className="settings__report-ok">
              <Icon name="check" /> Saved ({fmtBytes(bundle.bytes)})
            </span>
            <PathWell path={bundle.path}>
              <button
                className="button--quiet"
                onClick={() => void settingsApi.revealFile(bundle.path)}
              >
                Show in folder
              </button>
            </PathWell>
          </div>
        )}
      </Card>
      <Card title="Logs">
        <PathWell path={setup?.logsDir}>
          <button className="button--quiet" onClick={() => void settingsApi.openFolder("logs")}>
            Open folder
          </button>
        </PathWell>
      </Card>
    </section>
  );
}

function About({ setup }: { setup: SetupState | null }) {
  const [info, setInfo] = useState<AppInfo | null>(null);
  useEffect(() => {
    void (async () => setInfo(await settingsApi.appInfo()))();
  }, []);
  return (
    <section>
      <Head title="About" />
      <Card>
        <p className="settings__about">
          <b>Dailies {info?.version ?? "…"}</b>
          <span className="muted">
            {info?.os} {info?.arch}
          </span>
        </p>
        <dl className="settings__dl">
          <dt>Library</dt>
          <dd className="settings__mono">{setup?.libraryRoot}</dd>
          <dt>Models</dt>
          <dd className="settings__mono">{setup?.modelsDir}</dd>
          <dt>Settings file</dt>
          <dd className="settings__mono">{setup?.configDir}</dd>
        </dl>
      </Card>
      <Card title="Helper programs">
        <table className="settings__table">
          <tbody>
            {info?.sidecars.map((s) => (
              <tr key={s.name}>
                <td>{s.name}</td>
                <td>
                  {s.version ?? (
                    <span className="error">
                      <Icon name="error" size={14} /> {s.error}
                    </span>
                  )}
                </td>
                <td className="muted settings__mono">{s.path}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </Card>
    </section>
  );
}
