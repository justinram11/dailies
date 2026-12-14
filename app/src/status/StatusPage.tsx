import "./StatusPage.css";
import { useCallback, useEffect, useRef, useState } from "react";
import { api, mediaUrl, type JobRow, type MediaAccess, type Status } from "../api";
import type { SettingsSection } from "../settings/SettingsPage";
import { BackupSummary } from "./Backup";
import { Ingest } from "./Ingest";
import { Mcp } from "./Mcp";
import { runDemoSelftest, runMediaSelftest, type SelftestResult } from "../selftest/media";

function fmtProgress(p: number | null): string {
  return p == null ? "" : `${Math.round(p * 100)}%`;
}

export function StatusPage({ onOpenSettings }: { onOpenSettings: (s: SettingsSection) => void }) {
  const [status, setStatus] = useState<Status | null>(null);
  const [jobs, setJobs] = useState<JobRow[]>([]);
  const [access, setAccess] = useState<MediaAccess | null>(null);
  const [selftest, setSelftest] = useState<SelftestResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const selftestStarted = useRef(false);

  const refresh = useCallback(async () => {
    try {
      const [s, j] = await Promise.all([api.status(), api.listJobs()]);
      setStatus(s);
      setJobs(j);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const runSelftest = useCallback(async (a: MediaAccess) => {
    if (!videoRef.current || !a.selftest) return;
    const result = await runMediaSelftest(mediaUrl(a, "proxies", a.selftest), videoRef.current);
    setSelftest(result);
    const demo = a.selftestDemo ? await runDemoSelftest() : null;
    await api.reportSelftest({ ...result, ok: result.ok && (demo?.ok ?? true), demo });
  }, []);

  useEffect(() => {
    // Initial load: async callbacks set state after the awaits, not synchronously.
    void (async () => {
      await refresh();
      const a = await api.mediaAccess();
      setAccess(a);
      if (a.selftest && !selftestStarted.current) {
        selftestStarted.current = true;
        await runSelftest(a);
      }
    })();
  }, [refresh, runSelftest]);

  useEffect(() => {
    // Live job progress: patch the row from each event, re-fetch on state changes.
    const unlisten = api.onJobEvent((ev) => {
      if (ev.state === "progress") {
        setJobs((rows) =>
          rows.map((r) =>
            r.id === ev.jobId ? { ...r, progress: ev.progress, state: "running" } : r,
          ),
        );
      } else {
        void refresh();
      }
    });
    return () => {
      void unlisten.then((f) => f());
    };
  }, [refresh]);

  return (
    <div className="status-page">
      <header className="status-page__header">
        <h1>Status</h1>
        {status && (
          <span className="muted">
            v{status.version} · {status.library} · service {status.baseUrl}
          </span>
        )}
      </header>
      {error && <p className="error">{error}</p>}

      <Ingest />

      <BackupSummary onOpen={() => onOpenSettings("backup")} />

      <Mcp />

      <section>
        <h2>Processing</h2>
        {status && (
          <p>
            {status.paused ? "Paused" : "Running"} · {status.jobs.running} running ·{" "}
            {status.jobs.queued} queued · {status.jobs.done} done · {status.jobs.failed} failed
          </p>
        )}
        <div className="row">
          <button
            onClick={async () => {
              await api.setPaused(!status?.paused);
              await refresh();
            }}
          >
            {status?.paused ? "Resume" : "Pause"}
          </button>
          {status?.demoEnabled && (
            <button
              onClick={async () => {
                await api.addDemoJob();
                await refresh();
              }}
            >
              Run demo job
            </button>
          )}
        </div>
        <table>
          <thead>
            <tr>
              <th>Job</th>
              <th>Clip</th>
              <th>Stage</th>
              <th>State</th>
              <th>Try</th>
              <th>Progress</th>
              <th>Last error</th>
            </tr>
          </thead>
          <tbody>
            {jobs.map((j) => (
              <tr key={j.id} className={`state-${j.state}`}>
                <td>{j.id}</td>
                <td>{j.clipId}</td>
                <td>{j.kind}</td>
                <td>{j.state}</td>
                <td>{j.attempts}</td>
                <td>
                  <progress value={j.progress ?? 0} max={1} /> {fmtProgress(j.progress)}
                </td>
                <td className="muted">
                  {j.lastError}
                  {j.state === "failed" && (
                    <button onClick={() => void api.retryJob(j.id).then(refresh)}>Retry</button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </section>

      <section>
        <h2>Media self-test</h2>
        <p className="muted">
          Plays a file from the service with <code>crossorigin="anonymous"</code>, seeks, and
          uploads a frame to WebGL. Start the app with{" "}
          <code>DAILIES_SELFTEST_MEDIA=&lt;mp4&gt;</code>.
        </p>
        <video ref={videoRef} width={320} controls />
        {access?.selftest && (
          <div>
            <button onClick={() => access && void runSelftest(access)}>Run again</button>
          </div>
        )}
        {selftest && <pre>{JSON.stringify(selftest, null, 2)}</pre>}
      </section>
    </div>
  );
}
