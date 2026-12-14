// Recently deleted (reached from the Library page): clips removed from the library, newest
// deletion first, in two groups. "In Recently deleted" kept their files (one-click Restore,
// or Delete footage); "Footage deleted" come back only from the backup (Restore from backup
// downloads them; the progress comes as backup-event rehydrateProgress). Same multi-select
// as the grid: by clip id, Shift for a range, Ctrl/Cmd or the box for one, Esc clears.
import { useCallback, useEffect, useMemo, useState, type KeyboardEvent } from "react";
import { api, type DeletedClip } from "../api";
import { fmtAgo, fmtBytes, fmtDateShort, fmtDuration, fmtWhen, plural } from "../format";
import { Sprite } from "../library/Sprite";
import { useMedia } from "../media";
import { clickIntent, type Mods } from "../selection";
import { deleteResult, useClipResult, type ClipResult } from "./clipResult";
import { ClipToast } from "./ClipToast";
import { DeleteDialog } from "./DeleteDialog";
import { Icon } from "../settings/ui";
import { SelectionHead } from "./ClipActionBar";
import { useSelection } from "./useSelection";
import "./Clips.css";

interface Props {
  onBack: () => void;
  /** The library changed (restored clips are back in the grid). */
  onChanged: () => void;
}

const KEYS_HINT = "Shift-click: a range · Ctrl-click: one more · Esc: clear";

export function RecentlyDeletedPage({ onBack, onChanged }: Props) {
  const [list, setList] = useState<DeletedClip[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<"restore" | "download" | null>(null);
  const [purging, setPurging] = useState<number[] | null>(null);
  /** Download progress of Restore from backup: bytes per clip file. */
  const [progress, setProgress] = useState<Map<string, number>>(new Map());
  const [downloadTotal, setDownloadTotal] = useState(0);
  const { spriteFor } = useMedia();

  const load = useCallback(async () => {
    try {
      setList(await api.deletedClips());
      setError(null);
    } catch (e) {
      setError(String(e).replace(/^Error:\s*/, ""));
    }
  }, []);
  useEffect(() => {
    void (async () => {
      await Promise.resolve();
      await load();
    })();
  }, [load]);

  const refresh = useCallback(() => {
    void load();
    onChanged();
  }, [load, onChanged]);
  const toast = useClipResult(refresh);

  const trash = useMemo(() => (list ?? []).filter((c) => c.deletedState === "trash"), [list]);
  const purged = useMemo(() => (list ?? []).filter((c) => c.deletedState === "purged"), [list]);
  const order = useMemo(() => [...trash, ...purged].map((c) => c.id), [trash, purged]);
  const byId = useMemo(() => new Map((list ?? []).map((c) => [c.id, c])), [list]);
  const pick = useSelection(order);
  const chosen = pick.ids.map((id) => byId.get(id)!).filter(Boolean);
  const toRestore = chosen.filter((c) => c.deletedState === "trash").map((c) => c.id);
  const fromBackup = chosen.filter((c) => c.deletedState === "purged" && c.restorable);
  const noBackup = chosen.filter((c) => c.deletedState === "purged" && !c.restorable).length;
  const fromBackupBytes = fromBackup.reduce((a, c) => a + c.downloadBytes, 0);

  // Download progress while restoring from the backup.
  useEffect(() => {
    if (busy !== "download") return;
    const un = api.onBackupEvent((ev) => {
      if (ev.type !== "rehydrateProgress" || !("clipId" in ev)) return;
      const p = ev as { clipId: number; fileId: number; bytes: number };
      setProgress((m) => new Map(m).set(`${p.clipId}:${p.fileId}`, p.bytes));
    });
    return () => void un.then((f) => f());
  }, [busy]);
  const downloaded = [...progress.values()].reduce((a, b) => a + b, 0);

  const restore = async (ids: number[], kind: "restore" | "download", bytes = 0) => {
    setBusy(kind);
    setProgress(new Map());
    setDownloadTotal(bytes);
    try {
      const o = await api.restoreClips(ids);
      const parts: string[] = [];
      if (o.restored.length) parts.push(`Restored ${plural(o.restored.length, "clip")}.`);
      if (o.fromBackup.length)
        parts.push(
          `Downloaded ${plural(o.fromBackup.length, "clip")} from the backup; ${o.fromBackup.length === 1 ? "it is" : "they are"} being processed again.`,
        );
      if (o.failed.length)
        parts.push(
          `Not restored: ${o.failed.map((f) => `${byId.get(f.clipId)?.originalName ?? `clip ${f.clipId}`} (${f.reason})`).join("; ")}.`,
        );
      const r: ClipResult = {
        text: parts.join(" ") || "Nothing was restored.",
        auditId: o.auditId,
        error: o.failed.length > 0 && o.restored.length + o.fromBackup.length === 0,
      };
      toast.show(r);
      refresh();
    } catch (e) {
      toast.fail(e);
    } finally {
      setBusy(null);
    }
  };

  const onPick = (id: number, e: { shiftKey?: boolean; ctrlKey?: boolean; metaKey?: boolean }) =>
    // Nothing here opens: a plain click always selects.
    pick.toggle(id, { shift: clickIntent(true, e) === "range" });

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.defaultPrevented) return;
    if (e.key === "Escape" && pick.count > 0) {
      pick.clear();
      e.preventDefault();
    } else if ((e.key === "a" || e.key === "A") && (e.ctrlKey || e.metaKey) && !e.altKey) {
      const t = e.target as HTMLElement;
      if (t.tagName === "INPUT" && (t as HTMLInputElement).type === "text") return;
      pick.all();
      e.preventDefault();
    }
  };

  return (
    <div className="deleted" onKeyDown={onKeyDown}>
      <div className="deleted__head">
        <button className="button--quiet" onClick={onBack}>
          ← Library
        </button>
        <h1>Recently deleted</h1>
        <p className="muted">
          Clips you remove from the library wait here with their files until you delete their
          footage. Clips whose footage was deleted come back from the backup.
        </p>
      </div>

      <div className="deleted__body">
        {error && (
          <p className="alert" role="alert">
            {error}
          </p>
        )}
        {list == null ? (
          !error && <p className="muted">Loading…</p>
        ) : list.length === 0 ? (
          <div className="empty-state">
            <p className="empty-state__title">Nothing deleted</p>
            <p className="empty-state__hint">
              Clips you remove from the library (select them, then Delete) show up here.
            </p>
          </div>
        ) : (
          <>
            {trash.length > 0 && (
              <section aria-labelledby="deleted-trash">
                <h2 id="deleted-trash" className="deleted__label">
                  In Recently deleted <span className="deleted__count">{trash.length}</span>
                </h2>
                <p className="deleted__hint muted">
                  Their files are still on this computer: Restore puts them back in one go.
                </p>
                <ul className="deleted__tiles" aria-label="In Recently deleted">
                  {trash.map((c) => (
                    <li
                      key={c.id}
                      className={`deleted__tile${pick.has(c.id) ? " deleted__tile--picked" : ""}`}
                      onClick={(e) => onPick(c.id, e)}
                      title={c.originalName}
                    >
                      <span className="deleted__media">
                        <Pick c={c} on={pick.has(c.id)} onPick={(m) => pick.toggle(c.id, m)} />
                        <Sprite url={spriteFor(c)} thumbs={c.thumbs} />
                        <span className="clip-tile__duration badge">
                          {fmtDuration(c.durationS)}
                        </span>
                      </span>
                      <span className="deleted__name">{c.originalName}</span>
                      <span className="deleted__meta muted">
                        {c.localDate ? fmtDateShort(c.localDate) : "No date"} · deleted{" "}
                        <span title={fmtWhen(c.deletedAt)}>{fmtAgo(c.deletedAt)}</span>
                      </span>
                    </li>
                  ))}
                </ul>
              </section>
            )}
            {purged.length > 0 && (
              <section aria-labelledby="deleted-purged">
                <h2 id="deleted-purged" className="deleted__label">
                  Footage deleted <span className="deleted__count">{purged.length}</span>
                </h2>
                <p className="deleted__hint muted">
                  Their files are gone from this computer. Those with a backup copy can be
                  downloaded back.
                </p>
                <ul className="deleted__rows" aria-label="Footage deleted">
                  {purged.map((c) => (
                    <li
                      key={c.id}
                      className={`deleted__row${pick.has(c.id) ? " deleted__row--picked" : ""}`}
                      onClick={(e) => onPick(c.id, e)}
                    >
                      <Pick c={c} on={pick.has(c.id)} onPick={(m) => pick.toggle(c.id, m)} />
                      <span className="deleted__name">{c.originalName}</span>
                      <span className="deleted__meta muted tabular">
                        {c.localDate ? fmtDateShort(c.localDate) : "No date"} ·{" "}
                        {fmtDuration(c.durationS)}
                      </span>
                      <span className="deleted__meta muted">
                        deleted <span title={fmtWhen(c.deletedAt)}>{fmtAgo(c.deletedAt)}</span>
                      </span>
                      {c.restorable ? (
                        <span className="deleted__backup deleted__backup--ok">
                          <Icon name="cloud" size={14} /> Backup copy · {fmtBytes(c.downloadBytes)}{" "}
                          to download
                        </span>
                      ) : (
                        <span className="deleted__backup deleted__backup--none">
                          <Icon name="warn" size={14} /> No backup copy; re-import the card with
                          &lsquo;Import anyway&rsquo; to bring it back
                        </span>
                      )}
                    </li>
                  ))}
                </ul>
              </section>
            )}
          </>
        )}
      </div>

      {purging && (
        <DeleteDialog
          clipIds={purging}
          purgeOnly
          onClose={() => setPurging(null)}
          onDone={(o, purge) => {
            toast.show(deleteResult(o, purge));
            refresh();
          }}
        />
      )}
      <div className="clip-dock">
        <ClipToast result={toast.result} onUndo={toast.undo} onDismiss={toast.dismiss} />
        {pick.count > 0 && (
          <div className="clip-actions">
            <div className="clip-actions__bar" role="toolbar" aria-label="Selected clips">
              <SelectionHead
                n={pick.count}
                total={pick.total}
                onAll={pick.all}
                onNone={pick.clear}
                keys={KEYS_HINT}
              />
              <button
                className="button--primary"
                disabled={!!busy || toRestore.length === 0}
                onClick={() => void restore(toRestore, "restore")}
              >
                {busy === "restore"
                  ? "Restoring…"
                  : `Restore${toRestore.length ? ` (${toRestore.length})` : ""}`}
              </button>
              <button
                disabled={!!busy || fromBackup.length === 0}
                title={
                  fromBackup.length
                    ? `Downloads ${fmtBytes(fromBackupBytes)} from the backup`
                    : "None of the selected clips can come back from the backup"
                }
                onClick={() =>
                  void restore(
                    fromBackup.map((c) => c.id),
                    "download",
                    fromBackupBytes,
                  )
                }
              >
                {busy === "download"
                  ? "Downloading…"
                  : `Restore from backup${fromBackup.length ? ` (${fromBackup.length} · ${fmtBytes(fromBackupBytes)})` : ""}`}
              </button>
              {noBackup > 0 ? (
                <span className="clip-actions__note">
                  <Icon name="warn" size={14} />{" "}
                  {plural(noBackup, "selected clip has", "selected clips have")} no backup copy
                </span>
              ) : (
                <span className="clip-actions__hint muted">{KEYS_HINT}</span>
              )}
              <button
                className="button--danger clip-actions__delete"
                disabled={!!busy || toRestore.length === 0}
                onClick={() => setPurging(toRestore)}
              >
                <Icon name="remove" size={14} /> Delete footage
                {toRestore.length ? ` (${toRestore.length})` : ""}…
              </button>
            </div>
            {busy === "download" && (
              <div className="clip-actions__form" role="status">
                <span className="clip-actions__label">
                  Downloading from the backup:{" "}
                  {downloaded > 0
                    ? `${fmtBytes(downloaded)} of ${fmtBytes(downloadTotal)}`
                    : `${fmtBytes(downloadTotal)}…`}
                </span>
                <progress
                  className="clip-actions__progress"
                  max={Math.max(1, downloadTotal)}
                  value={downloaded > 0 ? Math.min(downloaded, downloadTotal) : undefined}
                />
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}

/** The selection box of a deleted clip: Space toggles, Shift+Space / Shift-click a range. */
function Pick({ c, on, onPick }: { c: DeletedClip; on: boolean; onPick: (m: Mods) => void }) {
  return (
    <input
      type="checkbox"
      className="media-check deleted__check"
      aria-label={`Select ${c.originalName}`}
      checked={on}
      onChange={() => {}}
      onClick={(e) => {
        e.stopPropagation();
        onPick({ shift: e.shiftKey });
      }}
      onKeyDown={(e) => {
        // Shift+Space: the range (a plain Space is the checkbox's own click).
        if (e.key === " " && e.shiftKey) {
          e.preventDefault();
          onPick({ shift: true });
        }
      }}
    />
  );
}
