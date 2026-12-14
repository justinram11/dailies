// First-run wizard (P10-T1): library folder → LUTs → models → backup (the P9-T1 connect flow;
// the user signs in to Google in their own browser) → their voice (optional, P6-T3) → start
// on login. Every step can be skipped; "Finish" remembers it and restarts processing so new
// models are used. Shown when setup isn't done and the library has no clips; Settings →
// General → "Run setup again" opens it later. Layout and states: phase-3-ui-notes.md,
// "First-run wizard".
import "./FirstRunWizard.css";
import { useEffect, useId, useRef, useState } from "react";
import { api, type PeopleOverview } from "../api";
import { useDialog } from "../people/useDialog";
import { Backup } from "../status/Backup";
import { ModelManager } from "../settings/ModelManager";
import { LutImporter, LutStatus } from "../settings/SettingsPage";
import { settingsApi, type SetupState } from "../settings/settingsApi";
import { Icon } from "../settings/ui";

const STEPS = ["Library", "LUTs", "Models", "Backup", "Your voice", "Start"] as const;

/** Esc does nothing here: leaving setup is a choice with a button ("Skip setup"). */
const stay = () => {};

export function FirstRunWizard({ onDone }: { onDone: () => void }) {
  const [step, setStep] = useState(0);
  const [setup, setSetup] = useState<SetupState | null>(null);
  const [downloading, setDownloading] = useState(false);
  const [finishing, setFinishing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const panel = useDialog<HTMLDivElement>(stay);
  const body = useRef<HTMLDivElement>(null);
  const titleId = useId();

  const reload = async () => setSetup(await settingsApi.setupState());
  useEffect(() => {
    void (async () => setSetup(await settingsApi.setupState()))();
    // The model list is only mounted on its step; the footer note follows the downloads
    // from any step.
    const un = settingsApi.onModelEvent((ev) => setDownloading(ev.type !== "idle"));
    return () => void un.then((f) => f());
  }, []);

  const go = (i: number) => {
    setStep(i);
    // A new step starts at its top.
    requestAnimationFrame(() => {
      if (body.current) body.current.scrollTop = 0;
    });
    void reload();
  };

  const finish = async () => {
    setFinishing(true);
    setError(null);
    try {
      await settingsApi.setupFinish();
      onDone();
    } catch (e) {
      setError(String(e));
      setFinishing(false);
    }
  };

  /** Steps whose result is known from the setup state get a check in the step list. */
  const done = [
    false,
    (setup?.profilesWithLut.length ?? 0) > 0,
    false,
    setup?.backupConfigured ?? false,
    false,
    false,
  ];
  const last = step === STEPS.length - 1;

  return (
    <div className="wizard">
      <div
        ref={panel}
        className="wizard__panel"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
      >
        <header className="wizard__header">
          <div className="wizard__title">
            <h1 id={titleId}>Set up Dailies</h1>
            <span className="muted tabular" role="status">
              Step {step + 1} of {STEPS.length}
              <span className="visually-hidden">: {STEPS[step]}</span>
            </span>
          </div>
          <ol className="wizard__steps">
            {STEPS.map((s, i) => (
              <li
                key={s}
                aria-current={i === step ? "step" : undefined}
                className={done[i] ? "wizard__steps-done" : undefined}
              >
                <button
                  className="wizard__step"
                  onClick={() => go(i)}
                  disabled={finishing}
                  aria-label={`Step ${i + 1}: ${s}${done[i] ? " (done)" : ""}`}
                >
                  <span className="wizard__num">
                    {done[i] ? <Icon name="check" size={12} /> : i + 1}
                  </span>
                  <span className="wizard__step-name">{s}</span>
                </button>
              </li>
            ))}
          </ol>
        </header>
        <div className="wizard__body" ref={body}>
          {step === 0 && <LibraryStep setup={setup} onChanged={reload} />}
          {step === 1 && <LutStep setup={setup} onChanged={reload} />}
          {step === 2 && (
            <section>
              <h2>Choose what Dailies should understand</h2>
              <p className="muted wizard__lead">
                Dailies understands footage with models that run on this computer; nothing is sent
                anywhere. Each feature switches on once its models are here. Downloads keep going in
                the background after you finish and resume if interrupted, so you don&apos;t have to
                wait on this step. You can change this later in Settings → Models.
              </p>
              <ModelManager compact onBusyChange={setDownloading} />
            </section>
          )}
          {step === 3 && (
            <section>
              <h2>Back up your footage</h2>
              <p className="muted wizard__lead">
                Dailies copies every original and the whole library to your Google Drive, or to a
                folder on another disk. Connecting opens Google&apos;s sign-in in your browser: you
                sign in there yourself, and Dailies only gets access to the files it creates. You
                can skip this and do it later in Settings → Backup &amp; storage.
              </p>
              <p className="wizard__note">
                <Icon name="down" />
                <span>
                  <b>Moving to a new computer?</b> Connect with the same Google client as before;
                  “Restore a library from this backup” then appears here.
                </span>
              </p>
              <Backup mode="setup" />
            </section>
          )}
          {step === 4 && <VoiceStep />}
          {step === 5 && <StartStep setup={setup} downloading={downloading} onStep={go} />}
          {error && (
            <p className="callout callout--error" role="alert">
              {error}
            </p>
          )}
        </div>
        <footer className="wizard__footer">
          <button className="button--quiet" onClick={() => void finish()} disabled={finishing}>
            Skip setup
          </button>
          <span className="wizard__spacer" />
          {downloading && (
            <span className="muted wizard__bg" role="status">
              <span className="wizard__pulse" aria-hidden="true" />
              Models are downloading
            </span>
          )}
          {step > 0 && (
            <button onClick={() => go(step - 1)} disabled={finishing}>
              Back
            </button>
          )}
          {/* One button for Next and Finish, so keyboard focus stays on it between steps. */}
          <button
            className="button--primary"
            data-autofocus
            disabled={finishing}
            onClick={() => (last ? void finish() : go(step + 1))}
          >
            {finishing ? "Starting…" : last ? "Finish" : "Next"}
          </button>
        </footer>
      </div>
    </div>
  );
}

function LibraryStep({
  setup,
  onChanged,
}: {
  setup: SetupState | null;
  onChanged: () => Promise<void>;
}) {
  const [path, setPath] = useState("");
  const [busy, setBusy] = useState(false);
  const [changed, setChanged] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const id = useId();
  return (
    <section>
      <h2>Where should your library live?</h2>
      <p className="muted wizard__lead">
        Originals copied from your cards, playback proxies, the database and the models all go here.
        Pick a drive with room for your footage: an hour of 4K is about 40–55 GB. If you already
        have a Dailies library on this computer, point at it.
      </p>
      <div className="wizard__field">
        <span className="wizard__label">Library folder</span>
        <div className="settings__path">
          <code>{setup?.libraryRoot ?? "…"}</code>
          {changed && (
            <span className="wizard__ok">
              <Icon name="check" size={14} /> Changed
            </span>
          )}
        </div>
        <span className="muted wizard__hint">
          This folder is fine for most people: press Next to keep it.
        </span>
      </div>
      <form
        className="wizard__field"
        onSubmit={async (e) => {
          e.preventDefault();
          if (!path.trim()) return;
          setBusy(true);
          setError(null);
          try {
            await settingsApi.setLibraryRoot(path.trim());
            setPath("");
            setChanged(true);
            await onChanged();
          } catch (err) {
            setError(String(err));
          } finally {
            setBusy(false);
          }
        }}
      >
        <label className="wizard__label" htmlFor={`${id}-path`}>
          Use another folder
        </label>
        <div className="settings__inputrow">
          <input
            id={`${id}-path`}
            type="text"
            spellCheck={false}
            placeholder={setup?.defaultLibraryRoot ?? "D:\\DailiesLibrary"}
            value={path}
            onChange={(e) => setPath(e.target.value)}
          />
          <button type="submit" disabled={busy || !path.trim()}>
            {busy ? "Switching…" : "Use this folder"}
          </button>
        </div>
        <span className="muted wizard__hint">
          Type or paste the full path. Dailies opens the library in that folder, or starts a new one
          there; nothing is moved.
        </span>
      </form>
      {error && (
        <p className="callout callout--error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}

function LutStep({
  setup,
  onChanged,
}: {
  setup: SetupState | null;
  onChanged: () => Promise<void>;
}) {
  return (
    <section>
      <h2>Add DJI&apos;s LUTs</h2>
      <p className="muted wizard__lead">
        D-Log and D-Log2 footage looks flat until it goes through DJI&apos;s Rec.709 LUT, and
        Dailies can&apos;t ship DJI&apos;s files. Skip this step if you don&apos;t shoot Log.
      </p>
      <ol className="wizard__howto">
        <li>
          Download “D-Log / D-Log2 to Rec.709” from DJI&apos;s Osmo Pocket 4 Pro download page.
        </li>
        <li>Unzip it.</li>
        <li>Import the unzipped folder below.</li>
      </ol>
      <div className="wizard__field">
        <span className="wizard__label">In your library now</span>
        <LutStatus setup={setup} />
      </div>
      <LutImporter onImported={() => void onChanged()} />
    </section>
  );
}

function VoiceStep() {
  const [overview, setOverview] = useState<PeopleOverview | null>(null);
  const [name, setName] = useState("Me");
  const [done, setDone] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const id = useId();
  useEffect(() => {
    void (async () => {
      try {
        setOverview(await api.peopleOverview());
      } catch {
        setOverview(null);
      }
    })();
  }, []);
  const op = overview?.operator ?? null;
  return (
    <section>
      <h2>
        Your voice <span className="wizard__optional">Optional</span>
      </h2>
      <p className="muted wizard__lead">
        If you film, your voice is the one heard most, close to the camera. Telling Dailies which
        voice is yours keeps it from being linked to whoever you are filming.
      </p>
      {done ? (
        <p className="callout callout--ok" role="status">
          {done}
        </p>
      ) : op ? (
        <form
          className="wizard__field"
          onSubmit={async (e) => {
            e.preventDefault();
            if (!name.trim()) return;
            setError(null);
            try {
              await api.peopleAction({
                kind: "enrol_operator",
                voice_cluster_id: op.cluster_id,
                name: name.trim(),
              });
              setDone(`Enrolled ${name.trim()} as the camera operator.`);
            } catch (err) {
              setError(String(err));
            }
          }}
        >
          <span>
            Dailies thinks voice group {op.cluster_id} is you. You can listen to it first in People
            and answer there instead.
          </span>
          <label className="wizard__label" htmlFor={`${id}-name`}>
            Your name
          </label>
          <div className="settings__inputrow settings__inputrow--short">
            <input
              id={`${id}-name`}
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
            />
            <button type="submit" className="button--primary" disabled={!name.trim()}>
              Yes, that&apos;s me
            </button>
          </div>
        </form>
      ) : (
        <div className="wizard__later">
          <b>Nothing to do yet</b>
          <span className="muted">
            There isn&apos;t enough footage to tell voices apart. After your first cards are
            processed, the People page asks “Is this you behind the camera?” with a sample to play.
          </span>
        </div>
      )}
      {error && (
        <p className="callout callout--error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}

function StartStep({
  setup,
  downloading,
  onStep,
}: {
  setup: SetupState | null;
  downloading: boolean;
  onStep: (i: number) => void;
}) {
  const [autostart, setAutostart] = useState<boolean | null>(null);
  useEffect(() => {
    void (async () => setAutostart(await api.startOnLogin()))();
  }, []);
  const luts = (setup?.profilesWithLut.length ?? 0) > 0;
  const rows: [string, boolean, string, number][] = [
    ["Library", true, setup?.libraryRoot ?? "…", 0],
    [
      "LUTs",
      luts,
      luts ? "Log footage is shown in Rec.709" : "Not added: Log footage will look flat",
      1,
    ],
    [
      "Models",
      true,
      downloading
        ? "Downloading in the background"
        : "Features switch on as their models are installed",
      2,
    ],
    [
      "Backup",
      setup?.backupConfigured ?? false,
      setup?.backupConfigured
        ? "Connected"
        : "Not connected: originals will only be on this computer",
      3,
    ],
  ];
  return (
    <section>
      <h2>Ready to start</h2>
      <ul className="wizard__summary">
        {rows.map(([label, ok, text, i]) => (
          <li key={label} className={ok ? undefined : "wizard__summary-todo"}>
            <span className="wizard__summary-icon">
              <Icon name={ok ? "check" : "warn"} size={14} />
            </span>
            <b>{label}</b>
            <span className={label === "Library" ? "settings__mono" : "muted"}>{text}</span>
            {!ok && (
              <button className="button--quiet" onClick={() => onStep(i)}>
                Go back to it
              </button>
            )}
          </li>
        ))}
      </ul>
      <label className="settings__check wizard__autostart">
        <input
          type="checkbox"
          checked={autostart ?? false}
          disabled={autostart == null}
          onChange={async (e) => setAutostart(await api.startOnLogin(e.target.checked))}
        />
        <span>
          <b>Start Dailies when I log in</b>
          <span className="muted">
            It stays in the tray: plug in the camera and the clips import and process by themselves,
            even with the window closed.
          </span>
        </span>
      </label>
      <p className="muted">
        Finish starts processing with the models you have. Then plug in your camera, or drop a card
        folder on the window, to import.
      </p>
    </section>
  );
}
