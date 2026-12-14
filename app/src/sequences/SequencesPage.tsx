// Sequences (P11-T1; M8 design pass, docs/plan/phase-3-ui-notes.md "Sequences UI"): the
// edits agents and the user build, as ordered clip ranges. Reorder, remove, trim in/out,
// then export (FCPXML / OTIO / EDL), render an MP4 or send to DaVinci Resolve. Every change
// is audited and the last one can be undone from the toast; clips are added from the
// Library's selection bar, a clip's detail panel ("Add to a sequence") or by an agent over
// MCP. The cut list is worked by keyboard: ↑ ↓ move between items, Alt+↑ / Alt+↓ reorder,
// Enter trims, Delete removes.
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import {
  api,
  type EditOutput,
  type OutputRequest,
  type SequenceAction,
  type SequenceInfo,
  type SequenceItem,
  type SequenceView,
} from "../api";
import { useClipResult } from "../clips/clipResult";
import { ClipToast } from "../clips/ClipToast";
import { fmtDuration, fmtTimecode, plural } from "../format";
import { Icon, Meter } from "../settings/ui";
import "../clips/Clips.css";
import "./Sequences.css";

interface Props {
  onOpenClip: (id: number, t?: number) => void;
}

const KIND_LABEL: Record<EditOutput["kind"], string> = {
  fcpxml: "FCPXML",
  otio: "OTIO",
  edl: "EDL",
  render: "MP4",
  resolve: "Resolve",
};

const FORMAT_TITLE: Record<"fcpxml" | "otio" | "edl", string> = {
  fcpxml: "Final Cut Pro XML: Final Cut Pro, DaVinci Resolve, Premiere Pro",
  otio: "OpenTimelineIO",
  edl: "CMX 3600 edit decision list: opens almost anywhere",
};

function secs(s: number): string {
  return `${s.toFixed(2)} s`;
}

const errText = (e: unknown) => String(e).replace(/^Error:\s*/, "");

/** What gets the focus once the list has been refetched after a change: an item's row or one
 * of its buttons (a moved item keeps the focus), or the row now at an index (after Remove). */
type FocusAfter = { id: number; part: string } | { index: number };

/** Why typed in/out seconds can't be saved (null: they can). */
function trimProblem(it: SequenceItem, t0: string, t1: string): string | null {
  const a = Number(t0);
  const b = Number(t1);
  if (!t0.trim() || !t1.trim() || !Number.isFinite(a) || !Number.isFinite(b)) return "Type seconds";
  if (a < 0) return "In can't be negative";
  if (b <= a) return "Out must be after In";
  if (it.clip_duration_s != null && b > it.clip_duration_s + 0.05)
    return `The clip ends at ${it.clip_duration_s.toFixed(1)} s`;
  return null;
}

export function SequencesPage({ onOpenClip }: Props) {
  const [list, setList] = useState<SequenceInfo[] | null>(null);
  const [current, setCurrent] = useState<number | null>(null);
  const [view, setView] = useState<SequenceView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [title, setTitle] = useState("");
  const [outDir, setOutDir] = useState("");
  const [draft, setDraft] = useState(true);
  const [fade, setFade] = useState(0);
  const [captions, setCaptions] = useState(false);
  const [trim, setTrim] = useState<{ id: number; t0: string; t1: string } | null>(null);
  /** The item whose row is in the tab order (a roving tabindex). */
  const [active, setActive] = useState<number | null>(null);
  const focusAfter = useRef<FocusAfter | null>(null);
  const tableRef = useRef<HTMLTableElement>(null);

  const loadList = useCallback(
    () =>
      api
        .sequences()
        .then((l) => {
          setList(l);
          setCurrent((c) => c ?? l[0]?.sequence_id ?? null);
        })
        .catch((e) => setError(errText(e))),
    [],
  );
  const loadView = useCallback(
    (id: number | null) =>
      id == null
        ? Promise.resolve().then(() => setView(null))
        : api
            .sequenceView(id)
            .then(setView)
            .catch((e) => setError(errText(e))),
    [],
  );
  useEffect(() => {
    void loadList();
    void api.exportDir().then(setOutDir, () => {});
  }, [loadList]);
  useEffect(() => {
    void loadView(current);
  }, [current, loadView]);
  // Follow running outputs.
  const running = view?.outputs.some((o) => o.state === "running") ?? false;
  useEffect(() => {
    if (!running) return;
    const t = window.setInterval(() => void loadView(current), 1000);
    return () => window.clearInterval(t);
  }, [running, current, loadView]);

  const reload = useCallback(
    () => void Promise.all([loadList(), loadView(current)]),
    [loadList, loadView, current],
  );
  const toast = useClipResult(reload);

  // After a change the rows are new: put the focus back where the user was working.
  useLayoutEffect(() => {
    const want = focusAfter.current;
    const table = tableRef.current;
    if (!want || !table || !view) return;
    focusAfter.current = null;
    const rows = [...table.querySelectorAll<HTMLElement>("tbody tr")];
    if (!rows.length) return;
    let el: HTMLElement | null | undefined;
    if ("index" in want) el = rows[Math.min(want.index, rows.length - 1)];
    else {
      const row = rows.find((r) => r.dataset.item === String(want.id));
      const part = row?.querySelector<HTMLButtonElement>(`[data-part="${want.part}"]`);
      // A button that is disabled now (the item reached an end) hands over to the row.
      el = part && !part.disabled ? part : row;
    }
    el?.focus();
  }, [view]);

  const act = (a: SequenceAction, what: string, then?: FocusAfter) =>
    api
      .sequenceAct(a)
      .then((o) => {
        toast.show({ text: `${what}.`, auditId: o.audit_id });
        setError(null);
        if (a.kind === "create" && o.sequence_id != null) setCurrent(o.sequence_id);
        if (then) focusAfter.current = then;
        return Promise.all([loadList(), loadView(a.kind === "create" ? o.sequence_id : current)]);
      })
      .catch(toast.fail);
  const output = (r: OutputRequest) =>
    api
      .sequenceOutput(r)
      .then(() => loadView(current))
      .catch(toast.fail);

  const create = () => {
    const t = title.trim();
    if (!t) return;
    setTitle("");
    void act({ kind: "create", title: t }, `Created “${t}”`);
  };

  const sid = view?.info.sequence_id ?? null;
  const dir = outDir.trim() || undefined;
  const items = view?.items ?? [];
  const tabStop = items.some((it) => it.item_id === active) ? active : (items[0]?.item_id ?? null);

  const move = (it: SequenceItem, i: number, by: -1 | 1, part: string) => {
    const to = i + by;
    if (sid == null || to < 0 || to >= items.length) return;
    void act(
      { kind: "move", sequence_id: sid, item_id: it.item_id, to },
      `Moved ${it.clip_name} ${by < 0 ? "up" : "down"} to ${to + 1} of ${items.length}`,
      { id: it.item_id, part },
    );
  };
  const remove = (it: SequenceItem, i: number) => {
    if (sid == null) return;
    void act(
      { kind: "remove", sequence_id: sid, item_id: it.item_id },
      `Removed ${it.clip_name} from the sequence`,
      { index: i },
    );
  };
  const startTrim = (it: SequenceItem) =>
    setTrim({ id: it.item_id, t0: String(it.t0), t1: String(it.t1) });
  const endTrim = (it: SequenceItem) => {
    setTrim(null);
    focusAfter.current = null;
    // The row is still there: hand the focus back to it.
    window.requestAnimationFrame(() =>
      tableRef.current?.querySelector<HTMLElement>(`tr[data-item="${it.item_id}"]`)?.focus(),
    );
  };
  const saveTrim = (it: SequenceItem, i: number) => {
    if (!trim || trimProblem(it, trim.t0, trim.t1)) return;
    const a = Number(trim.t0);
    const b = Number(trim.t1);
    setTrim(null);
    void act({ kind: "trim", item_id: it.item_id, t0: a, t1: b }, `Trimmed item ${i + 1}`, {
      id: it.item_id,
      part: "row",
    });
  };

  const onRowKey = (e: KeyboardEvent<HTMLTableRowElement>, it: SequenceItem, i: number) => {
    const target = e.target as HTMLElement;
    if (target.tagName === "INPUT") return;
    if (e.altKey && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
      e.preventDefault();
      move(it, i, e.key === "ArrowUp" ? -1 : 1, target.dataset.part ?? "row");
      return;
    }
    // The rest are the row's own keys, not its buttons'.
    if (target !== e.currentTarget || e.altKey || e.ctrlKey || e.metaKey) return;
    const rows = [...(tableRef.current?.querySelectorAll<HTMLElement>("tbody tr") ?? [])];
    const go = (to: number) => {
      e.preventDefault();
      rows[Math.max(0, Math.min(rows.length - 1, to))]?.focus();
    };
    if (e.key === "ArrowUp") go(i - 1);
    else if (e.key === "ArrowDown") go(i + 1);
    else if (e.key === "Home") go(0);
    else if (e.key === "End") go(rows.length - 1);
    else if (e.key === "Enter") {
      e.preventDefault();
      startTrim(it);
    } else if (e.key === "Delete") {
      e.preventDefault();
      remove(it, i);
    }
  };

  return (
    <div className="sequences">
      <aside className="sequences__list" aria-label="Sequences">
        <form
          className="sequences__new"
          onSubmit={(e) => {
            e.preventDefault();
            create();
          }}
        >
          <input
            type="text"
            placeholder="New sequence…"
            value={title}
            maxLength={120}
            onChange={(e) => setTitle(e.target.value)}
            aria-label="New sequence title"
          />
          <button type="submit" disabled={!title.trim()}>
            Create
          </button>
        </form>
        {list == null && !error && (
          <div role="status" aria-label="Loading the sequences">
            <div className="sequences__skeleton skeleton" />
            <div className="sequences__skeleton skeleton" />
          </div>
        )}
        {list?.length === 0 && (
          <p className="muted sequences__hint">Name a sequence above to start one.</p>
        )}
        <ul>
          {list?.map((s) => (
            <li key={s.sequence_id}>
              <button
                className="sequences__item"
                aria-current={s.sequence_id === current ? "true" : undefined}
                onClick={() => {
                  setTrim(null);
                  setCurrent(s.sequence_id);
                }}
              >
                <span className="sequences__title">{s.title}</span>
                <span className="sequences__meta tabular">
                  {s.items === 0
                    ? "Empty"
                    : `${plural(s.items, "item")} · ${fmtDuration(s.duration_s)}`}
                </span>
              </button>
            </li>
          ))}
        </ul>
      </aside>
      <section className="sequences__main">
        {error && (
          <p className="alert sequences__error" role="alert">
            {error}
          </p>
        )}
        {!view ? (
          list?.length === 0 ? (
            <div className="empty-state">
              <p className="empty-state__title">No sequences yet</p>
              <p className="empty-state__hint">
                A sequence is a rough cut: clips in order, each with an in and an out point, ready
                to export to an editor or render as an MP4.
              </p>
              <p className="empty-state__hint">
                Name one on the left, then add clips from the Library. Or ask an agent: “make a
                90-second recap of last Saturday”.
              </p>
            </div>
          ) : list != null && !error ? (
            <div className="empty-state">
              <p className="empty-state__title">No sequence selected</p>
              <p className="empty-state__hint">Pick one on the left.</p>
            </div>
          ) : null
        ) : (
          <>
            <header className="sequences__head">
              <h1>{view.info.title}</h1>
              <span className="muted tabular">
                {items.length === 0
                  ? "Empty"
                  : `${plural(items.length, "item")} · ${fmtDuration(view.info.duration_s)} long`}
              </span>
            </header>
            {items.length === 0 ? (
              <div className="empty-state sequences__empty">
                <p className="empty-state__title">Nothing in this sequence yet</p>
                <p className="empty-state__hint">
                  In the Library, select clips and choose <b>Add to sequence…</b> Or open a clip and
                  use <b>Sequences</b> under Rating and tags.
                </p>
              </div>
            ) : (
              <>
                <table className="sequences__table" ref={tableRef}>
                  <thead>
                    <tr>
                      <th className="sequences__num">#</th>
                      <th>Clip</th>
                      <th className="sequences__tc">In</th>
                      <th className="sequences__tc">Out</th>
                      <th className="sequences__tc sequences__col-length">Length</th>
                      <th className="sequences__col-range">Part of the clip</th>
                      <th className="sequences__tc sequences__col-at">Starts at</th>
                      <th>
                        <span className="visually-hidden">Actions</span>
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {items.map((it, i) => {
                      const editing = trim?.id === it.item_id ? trim : null;
                      const problem = editing ? trimProblem(it, editing.t0, editing.t1) : null;
                      // What the bar shows: the typed range while trimming.
                      const t0 = editing && !problem ? Number(editing.t0) : it.t0;
                      const t1 = editing && !problem ? Number(editing.t1) : it.t1;
                      const dur = it.clip_duration_s;
                      // Only the current row's controls are in the tab order.
                      const tab = tabStop === it.item_id ? 0 : -1;
                      const onTrimKey = (e: KeyboardEvent) => {
                        if (e.key === "Enter") {
                          e.preventDefault();
                          saveTrim(it, i);
                        } else if (e.key === "Escape") {
                          e.preventDefault();
                          e.stopPropagation();
                          endTrim(it);
                        }
                      };
                      return (
                        <tr
                          key={it.item_id}
                          data-item={it.item_id}
                          data-part="row"
                          className={editing ? "sequences__row--editing" : undefined}
                          tabIndex={tab}
                          aria-label={`Item ${i + 1} of ${items.length}: ${it.clip_name}, ${fmtTimecode(it.t0)} to ${fmtTimecode(it.t1)}`}
                          aria-keyshortcuts="Alt+ArrowUp Alt+ArrowDown Enter Delete"
                          onFocus={() => setActive(it.item_id)}
                          onKeyDown={(e) => onRowKey(e, it, i)}
                        >
                          <td className="sequences__num tabular muted">{i + 1}</td>
                          <td className="sequences__clip-cell">
                            <button
                              className="sequences__clip"
                              tabIndex={tab}
                              title="Open the clip at its in point"
                              onClick={() => onOpenClip(it.clip_id, it.t0)}
                            >
                              {it.clip_name}
                            </button>
                            {it.note && <div className="muted sequences__note">{it.note}</div>}
                          </td>
                          {editing ? (
                            <>
                              <td className="sequences__tc">
                                <input
                                  type="number"
                                  step="0.1"
                                  min="0"
                                  max={dur ?? undefined}
                                  value={editing.t0}
                                  autoFocus
                                  aria-label="In, seconds"
                                  aria-invalid={!!problem}
                                  onChange={(e) => setTrim({ ...editing, t0: e.target.value })}
                                  onKeyDown={onTrimKey}
                                />
                              </td>
                              <td className="sequences__tc">
                                <input
                                  type="number"
                                  step="0.1"
                                  min="0"
                                  max={dur ?? undefined}
                                  value={editing.t1}
                                  aria-label="Out, seconds"
                                  aria-invalid={!!problem}
                                  onChange={(e) => setTrim({ ...editing, t1: e.target.value })}
                                  onKeyDown={onTrimKey}
                                />
                              </td>
                              <td
                                className={`sequences__tc sequences__col-length tabular${problem ? " sequences__problem" : ""}`}
                                role="status"
                              >
                                {problem ?? secs(t1 - t0)}
                              </td>
                            </>
                          ) : (
                            <>
                              <td className="sequences__tc tabular">{fmtTimecode(it.t0)}</td>
                              <td className="sequences__tc tabular">{fmtTimecode(it.t1)}</td>
                              <td className="sequences__tc sequences__col-length tabular">
                                {secs(it.t1 - it.t0)}
                              </td>
                            </>
                          )}
                          <td className="sequences__col-range">
                            {dur != null && dur > 0 && (
                              <span
                                className="sequences__range"
                                title={`${fmtTimecode(t0)} to ${fmtTimecode(t1)} of ${fmtTimecode(dur)}`}
                              >
                                <span className="sequences__range-track" aria-hidden="true">
                                  <span
                                    className="sequences__range-used"
                                    style={{
                                      left: `${Math.min(100, (t0 / dur) * 100)}%`,
                                      width: `${Math.max(1, Math.min(100, ((t1 - t0) / dur) * 100))}%`,
                                    }}
                                  />
                                </span>
                                <span className="sequences__range-of muted tabular">
                                  of {fmtTimecode(dur)}
                                </span>
                              </span>
                            )}
                          </td>
                          <td className="sequences__tc sequences__col-at tabular muted">
                            {fmtTimecode(it.record_in)}
                          </td>
                          <td className="sequences__actions">
                            {editing ? (
                              <>
                                <button
                                  className="button--primary"
                                  disabled={!!problem}
                                  onClick={() => saveTrim(it, i)}
                                >
                                  Save
                                </button>
                                <button className="button--quiet" onClick={() => endTrim(it)}>
                                  Cancel
                                </button>
                              </>
                            ) : (
                              <>
                                <button
                                  className="sequences__move"
                                  data-part="up"
                                  tabIndex={tab}
                                  aria-label={`Move ${it.clip_name} up`}
                                  title="Move up (Alt+↑)"
                                  disabled={i === 0}
                                  onClick={() => move(it, i, -1, "up")}
                                >
                                  ↑
                                </button>
                                <button
                                  className="sequences__move"
                                  data-part="down"
                                  tabIndex={tab}
                                  aria-label={`Move ${it.clip_name} down`}
                                  title="Move down (Alt+↓)"
                                  disabled={i === items.length - 1}
                                  onClick={() => move(it, i, 1, "down")}
                                >
                                  ↓
                                </button>
                                <button
                                  className="button--quiet"
                                  tabIndex={tab}
                                  title="Change the in and out points (Enter)"
                                  aria-label={`Trim ${it.clip_name}`}
                                  onClick={() => startTrim(it)}
                                >
                                  Trim
                                </button>
                                <button
                                  className="button--quiet sequences__remove"
                                  tabIndex={tab}
                                  title="Take it out of the sequence (Delete). The clip stays in the library."
                                  aria-label={`Remove ${it.clip_name} from the sequence`}
                                  onClick={() => remove(it, i)}
                                >
                                  Remove
                                </button>
                              </>
                            )}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
                <p className="sequences__keys muted" aria-hidden="true">
                  <span>
                    <kbd>↑</kbd> <kbd>↓</kbd> move between items
                  </span>
                  <span>
                    <kbd>Alt</kbd> <kbd>↑</kbd> <kbd>↓</kbd> reorder
                  </span>
                  <span>
                    <kbd>Enter</kbd> trim
                  </span>
                  <span>
                    <kbd>Del</kbd> remove
                  </span>
                </p>
              </>
            )}
            {sid != null && items.length > 0 && (
              <section className="sequences__out" aria-labelledby="sequences-out">
                <h2 id="sequences-out" className="sequences__label">
                  Export and render
                </h2>
                <label className="sequences__dir">
                  <span className="muted">Save to</span>
                  <input
                    type="text"
                    value={outDir}
                    spellCheck={false}
                    onChange={(e) => setOutDir(e.target.value)}
                    aria-label="Output folder"
                  />
                </label>
                <div className="sequences__make">
                  <div className="sequences__card">
                    <h3>For an editor</h3>
                    <p className="muted">
                      The cut as a timeline of your original files, to finish in an editor.
                    </p>
                    <div className="sequences__buttons">
                      {(["fcpxml", "otio", "edl"] as const).map((f) => (
                        <button
                          key={f}
                          title={FORMAT_TITLE[f]}
                          aria-label={`Export ${KIND_LABEL[f]}`}
                          onClick={() =>
                            void output({
                              kind: "export",
                              sequence_id: sid,
                              format: f,
                              out_dir: dir,
                            })
                          }
                        >
                          <Icon name="down" size={14} /> {KIND_LABEL[f]}
                        </button>
                      ))}
                      <button
                        title="Creates a new DaVinci Resolve project (Resolve Studio, external scripting on)"
                        onClick={() => void output({ kind: "resolve", sequence_id: sid })}
                      >
                        Send to Resolve
                      </button>
                    </div>
                  </div>
                  <div className="sequences__card">
                    <h3>Quick render</h3>
                    <p className="muted">An MP4 of the cut as it stands, to watch or share.</p>
                    <div className="sequences__buttons">
                      <label title="Renders from the proxies: fast, lower quality">
                        <input
                          type="checkbox"
                          checked={draft}
                          onChange={(e) => setDraft(e.target.checked)}
                        />
                        Draft (from proxies)
                      </label>
                      <label>
                        <input
                          type="checkbox"
                          checked={captions}
                          onChange={(e) => setCaptions(e.target.checked)}
                        />
                        Captions
                      </label>
                      <label>
                        Crossfade{" "}
                        <input
                          type="number"
                          className="sequences__fade"
                          min="0"
                          max="2"
                          step="0.25"
                          value={fade}
                          onChange={(e) => setFade(Number(e.target.value))}
                        />{" "}
                        s
                      </label>
                      <button
                        className="button--primary sequences__render"
                        onClick={() =>
                          void output({
                            kind: "render",
                            sequence_id: sid,
                            draft,
                            crossfade_s: fade,
                            captions,
                            out_dir: dir,
                          })
                        }
                      >
                        Render MP4
                      </button>
                    </div>
                  </div>
                </div>
              </section>
            )}
            {view.outputs.length > 0 && (
              <section aria-labelledby="sequences-outputs">
                <h2 id="sequences-outputs" className="sequences__label">
                  Recent outputs
                </h2>
                <ul className="sequences__outputs">
                  {view.outputs.map((o) => (
                    <li key={o.output_id} className={`sequences__output--${o.state}`}>
                      <span className="sequences__kind">{KIND_LABEL[o.kind]}</span>
                      {o.state === "running" ? (
                        <>
                          <span className="sequences__progress">
                            <Meter
                              value={o.progress ?? 0}
                              max={1}
                              label={`${KIND_LABEL[o.kind]} progress`}
                            />
                          </span>
                          <span className="muted tabular">
                            {o.progress != null ? `${Math.round(o.progress * 100)}%` : "Working…"}
                          </span>
                        </>
                      ) : o.state === "failed" ? (
                        <span className="sequences__failed">
                          <Icon name="error" size={14} /> {o.error ?? "It didn't finish."}
                        </span>
                      ) : (
                        <>
                          <span className="sequences__done" role="img" aria-label="Done">
                            <Icon name="check" size={14} />
                          </span>
                          <span className="sequences__path" title={o.path ?? ""}>
                            {o.path ?? (o.kind === "resolve" ? "Sent to DaVinci Resolve" : "")}
                          </span>
                          {o.path && (
                            <button
                              className="button--quiet"
                              title="Show it in Explorer"
                              onClick={() => void api.revealOutput(o.path ?? "").catch(toast.fail)}
                            >
                              <Icon name="folder" size={14} /> Show
                            </button>
                          )}
                        </>
                      )}
                    </li>
                  ))}
                </ul>
              </section>
            )}
          </>
        )}
      </section>
      <ClipToast result={toast.result} onUndo={toast.undo} onDismiss={toast.dismiss} />
    </div>
  );
}
