// Exports (P12-T5): the phone's recent exports (kept on the PC for a week, D82), to save
// again, watch progress, or delete.
import { useState } from "react";
import { fmtAgo, fmtBytes } from "../format";
import type { PhoneExport } from "./api";
import { usePhone } from "./context";
import { Deliver, Progress } from "./ExportSheet";
import { useLoad } from "./hooks";
import { back, go } from "./router";
import { Icon, Problem, Spinner, TopBar } from "./ui";

function status(x: PhoneExport): string {
  if (x.state === "done") return x.available ? fmtBytes(x.bytes ?? 0) : "Deleted";
  if (x.state === "failed") return x.error === "cancelled from the phone" ? "Cancelled" : "Failed";
  return `${Math.round((x.progress ?? 0) * 100)}%`;
}

export function ExportsScreen() {
  const { backend } = usePhone();
  const list = useLoad(() => backend.exports(), [backend]);
  const [open, setOpen] = useState<number | null>(null);

  const remove = async (id: number) => {
    await backend.deleteExport(id).catch(() => {});
    await list.reload();
  };

  return (
    <div className="m-screen">
      <TopBar
        title="Exports"
        subtitle="Kept on your PC for a week"
        onBack={() => back({ name: "days" })}
        right={
          <button className="m-icon-btn" onClick={() => void list.reload()} aria-label="Refresh">
            <Icon name="refresh" />
          </button>
        }
      />
      <div className="m-scroll">
        {list.error != null && !list.data && (
          <Problem error={list.error} onRetry={() => void list.reload()} />
        )}
        {!list.data && list.loading && <Spinner />}
        {list.data?.length === 0 && (
          <p className="m-empty">No exports yet. Open a clip and tap Export.</p>
        )}
        <ul className="m-exports">
          {list.data?.map((x) => (
            <li key={x.exportId} className={`m-export${open === x.exportId ? " is-open" : ""}`}>
              <button
                className="m-export__row"
                onClick={() => setOpen(open === x.exportId ? null : x.exportId)}
              >
                <span className="m-export__name">{x.fileName ?? `Export ${x.exportId}`}</span>
                <span className="m-export__meta">
                  {x.source === "original" ? "Original" : "Proxy"}
                  {x.height ? ` · ${Math.min(x.width ?? x.height, x.height)}p` : ""} ·{" "}
                  {fmtAgo(x.startedAt)}
                </span>
                <span className={`m-export__state m-export__state--${x.state}`}>{status(x)}</span>
              </button>
              {open === x.exportId && (
                <div className="m-export__body">
                  {x.state === "done" ? (
                    <Deliver x={x} />
                  ) : x.state === "failed" ? (
                    <p className="m-error">{x.error}</p>
                  ) : (
                    <Progress
                      exportId={x.exportId}
                      downloadFirst={0}
                      onDone={() => void list.reload()}
                    />
                  )}
                  <div className="m-export__actions">
                    {x.clipId != null && (
                      <button
                        className="m-btn m-btn--quiet"
                        onClick={() => go({ name: "clip", id: x.clipId!, t: null })}
                      >
                        Open clip
                      </button>
                    )}
                    {x.state !== "running" && x.state !== "queued" && x.available && (
                      <button
                        className="m-btn m-btn--quiet m-btn--danger"
                        onClick={() => void remove(x.exportId)}
                      >
                        <Icon name="trash" /> Delete
                      </button>
                    )}
                  </div>
                </div>
              )}
            </li>
          ))}
        </ul>
      </div>
    </div>
  );
}
