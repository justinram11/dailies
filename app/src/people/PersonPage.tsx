// A person (P6-T4): name (rename), where they are seen and heard (newest first, with time
// ranges; click to open the clip there), who they are often with, their faces (remove a
// wrong one), faces that might be them (confirm), and "Forget this person" (P6-T5).
import { useCallback, useEffect, useMemo, useState } from "react";
import { api, type PeopleAction, type PersonPage as Page } from "../api";
import { Avatar, SourceTag, UndoBar, type LastAction } from "./Face";
import { PickFace, SelectBar } from "./FacePicker";
import { personFacesAction } from "./selection";
import { useFaceSelection } from "./useFaceSelection";
import { fmtDate, fmtRange } from "./format";
import { useDialog } from "./useDialog";
import "./People.css";

interface Props {
  personId: number;
  onBack: () => void;
  onPerson: (id: number) => void;
  onOpenClip: (clipId: number, t?: number) => void;
}

export function PersonPage({ personId, onBack, onPerson, onOpenClip }: Props) {
  const [page, setPage] = useState<Page | null | undefined>(undefined);
  const [error, setError] = useState<string | null>(null);
  const [last, setLast] = useState<LastAction | null>(null);
  const [busy, setBusy] = useState(false);
  const [renaming, setRenaming] = useState<string | null>(null);
  const [forgetting, setForgetting] = useState(false);

  const load = useCallback(async () => {
    try {
      setPage(await api.personPage(personId));
    } catch (e) {
      setError(String(e));
    }
  }, [personId]);

  useEffect(() => {
    void (async () => {
      await load();
    })();
  }, [load]);

  // Two multi-selects (by track id, pruned to the faces shown after every reload): the
  // person's faces ("Not them") and the faces that might be them ("Yes, it's them").
  const faceOrder = useMemo(() => (page?.faces ?? []).map((f) => f.track_id), [page]);
  const maybeOrder = useMemo(() => (page?.maybe_faces ?? []).map((f) => f.track_id), [page]);
  const mine = useFaceSelection(faceOrder);
  const maybe = useFaceSelection(maybeOrder);
  const selecting = mine.ids.length + maybe.ids.length > 0;
  const { clear: clearMine } = mine;
  const { clear: clearMaybe } = maybe;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const t = e.target as HTMLElement | null;
      if (t && t.tagName === "TEXTAREA") return;
      if (t && t.tagName === "INPUT" && (t as HTMLInputElement).type !== "checkbox") return;
      if (e.key !== "Escape" || forgetting) return;
      // Esc clears a selection first, then goes back.
      if (selecting) {
        clearMine();
        clearMaybe();
      } else onBack();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onBack, forgetting, selecting, clearMine, clearMaybe]);

  const act = async (a: PeopleAction | null, text: string) => {
    if (!a) return;
    setBusy(true);
    try {
      const r = await api.peopleAction(a);
      setLast({ text, auditId: a.kind === "undo" ? null : r.audit_id });
      setError(null);
      mine.clear();
      maybe.clear();
      await load();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  const faceWord = (k: number) => (k === 1 ? "a face" : `${k} faces`);

  if (page === undefined && !error) {
    return (
      <div className="people" aria-busy="true">
        <div className="skeleton people__skeleton" />
      </div>
    );
  }
  if (!page) {
    return (
      <div className="people">
        <div className="person__nav">
          <button className="button--quiet" onClick={onBack} title="Back (Esc)">
            ← People
          </button>
        </div>
        <div className="empty-state people__empty">
          <p className="empty-state__title">{error ? "Couldn't open this person" : "Not here"}</p>
          <p className="empty-state__hint">
            {error ?? "This person was forgotten or merged into someone else."}
          </p>
        </div>
      </div>
    );
  }
  const c = page.card;
  const name = c.name ?? `Person ${c.person_id}`;
  // Appearances grouped by day.
  const days: [string, typeof page.appearances][] = [];
  for (const a of page.appearances) {
    const d = a.local_date ?? "Unknown date";
    const g = days.find((x) => x[0] === d);
    if (g) g[1].push(a);
    else days.push([d, [a]]);
  }

  return (
    <div className="people person">
      <div className="person__nav">
        <button className="button--quiet" onClick={onBack} title="Back (Esc)">
          ← People
        </button>
      </div>
      <header className="person__head">
        <Avatar name={c.name} face={c.cover} size={96} />
        <div className="person__title">
          {renaming == null ? (
            <h1>
              {name}
              {c.is_operator && <span className="badge badge--quiet">Camera operator</span>}
            </h1>
          ) : (
            <form
              className="name-form"
              onSubmit={(e) => {
                e.preventDefault();
                if (renaming.trim()) {
                  void act(
                    { kind: "rename_person", person_id: c.person_id, name: renaming.trim() },
                    `Renamed to ${renaming.trim()}.`,
                  );
                }
                setRenaming(null);
              }}
            >
              <input
                type="text"
                value={renaming}
                aria-label="Name"
                autoFocus
                onFocus={(e) => e.target.select()}
                onKeyDown={(e) => e.key === "Escape" && setRenaming(null)}
                onChange={(e) => setRenaming(e.target.value)}
              />
              <button type="submit" className="button--primary" disabled={!renaming.trim()}>
                Save
              </button>
              <button type="button" onClick={() => setRenaming(null)}>
                Cancel
              </button>
            </form>
          )}
          <div className="person__facts">
            <SourceTag source={c.source} />
            <span>
              {c.clips} {c.clips === 1 ? "clip" : "clips"} · seen in {c.seen_clips}, heard in{" "}
              {c.heard_clips}
            </span>
            {c.first_date && (
              <span>
                First seen {fmtDate(c.first_date)}
                {c.last_date && c.last_date !== c.first_date && `, last ${fmtDate(c.last_date)}`}
              </span>
            )}
            <span className="muted">
              {page.face_refs} face and {page.voice.refs.length} voice exemplars
            </span>
          </div>
        </div>
        <div className="person__actions">
          <button onClick={() => setRenaming(name)} disabled={renaming != null}>
            Rename
          </button>
          <button className="button--quiet button--danger" onClick={() => setForgetting(true)}>
            Forget this person…
          </button>
        </div>
      </header>

      {page.often_with.length > 0 && (
        <section className="people__section">
          <h2 className="people__label">Often with</h2>
          <div className="person__chips">
            {page.often_with.map((o) => (
              <button key={o.person_id} className="chip" onClick={() => onPerson(o.person_id)}>
                {o.name ?? `Person ${o.person_id}`}{" "}
                <span className="muted tabular" title={`Together in ${o.clips} clips`}>
                  {o.clips}
                </span>
              </button>
            ))}
          </div>
        </section>
      )}

      <section className="people__section">
        <h2 className="people__label">
          Appearances{" "}
          {page.appearances.length > 0 && (
            <span className="people__count">{page.appearances.length}</span>
          )}
        </h2>
        {days.length === 0 && <p className="empty-state__hint">Not seen or heard anywhere yet.</p>}
        {days.map(([d, list]) => (
          <div key={d} className="person__day">
            <h3 className="person__date">{fmtDate(d)}</h3>
            <ul className="person__appearances">
              {list.map((a) => (
                <li key={a.clip_id} className="appearance">
                  <button
                    className="appearance__face"
                    tabIndex={-1}
                    aria-hidden="true"
                    onClick={() => onOpenClip(a.clip_id, a.ranges[0]?.t0)}
                  >
                    <Avatar name={c.name} face={a.face} size={48} />
                  </button>
                  <div className="appearance__body">
                    <button
                      className="appearance__clip"
                      onClick={() => onOpenClip(a.clip_id, a.ranges[0]?.t0)}
                      title="Open the clip"
                    >
                      {a.clip_name}
                    </button>
                    <SourceTag source={a.source} />
                    <span className="appearance__ranges">
                      {a.ranges.slice(0, 8).map((r, i) => (
                        <button
                          key={i}
                          className={`range range--${r.source}`}
                          onClick={() => onOpenClip(a.clip_id, r.t0)}
                          title={`${r.source === "seen" ? "Seen" : "Heard"}: open the clip here`}
                        >
                          {fmtRange(r.t0, r.t1)}
                        </button>
                      ))}
                      {a.ranges.length > 8 && <span className="muted">+{a.ranges.length - 8}</span>}
                    </span>
                  </div>
                </li>
              ))}
            </ul>
          </div>
        ))}
      </section>

      {page.maybe_faces.length > 0 && (
        <section className="people__section">
          <h2 className="people__label">Might be {name}</h2>
          <p className="muted people__section-note">
            These faces look a bit like {name} but not enough to name them automatically (a new
            haircut, glasses, years later). Confirming one teaches it.
          </p>
          <SelectBar
            count={maybe.ids.length}
            total={maybeOrder.length}
            onAll={maybe.all}
            onNone={maybe.clear}
          >
            <button
              className="button--primary"
              disabled={busy || maybe.ids.length === 0}
              onClick={() =>
                void act(
                  personFacesAction("confirm_face", c.person_id, maybe.sel, maybeOrder),
                  `Confirmed ${faceWord(maybe.ids.length)} as ${name}.`,
                )
              }
            >
              Yes, all {name}
            </button>
          </SelectBar>
          <ul className="person__faces">
            {page.maybe_faces.map((f) => (
              <li key={f.track_id} className="face-pick">
                <PickFace
                  face={f}
                  on={maybe.has(f.track_id)}
                  label={`Face in clip ${f.clip_id}`}
                  selecting={selecting}
                  onPick={(m) => maybe.click(f.track_id, m)}
                  onOpen={() => onOpenClip(f.clip_id, f.t)}
                />
                <button
                  className="button--primary face-pick__action"
                  disabled={busy}
                  onClick={() =>
                    void act(
                      { kind: "confirm_face", track_id: f.track_id, person_id: c.person_id },
                      `Confirmed: that's ${name}.`,
                    )
                  }
                >
                  Yes, it's them
                </button>
              </li>
            ))}
          </ul>
        </section>
      )}

      <section className="people__section">
        <h2 className="people__label">
          Faces{" "}
          {page.faces.length > 0 && <span className="people__count">{page.faces.length}</span>}
        </h2>
        {page.faces.length === 0 ? (
          <p className="empty-state__hint">No face yet (only heard).</p>
        ) : (
          <>
            <SelectBar
              count={mine.ids.length}
              total={faceOrder.length}
              onAll={mine.all}
              onNone={mine.clear}
            >
              <button
                className="button--danger"
                disabled={busy || mine.ids.length === 0}
                title={`These faces are not ${name}: take them off this person`}
                onClick={() =>
                  void act(
                    personFacesAction("reject_face", c.person_id, mine.sel, faceOrder),
                    `Removed ${faceWord(mine.ids.length)} from ${name}.`,
                  )
                }
              >
                Not {name}
              </button>
            </SelectBar>
            <ul className="person__faces">
              {page.faces.map((f) => (
                <li key={f.track_id} className="face-pick">
                  <PickFace
                    face={f}
                    on={mine.has(f.track_id)}
                    label={`Face in clip ${f.clip_id}`}
                    selecting={selecting}
                    onPick={(m) => mine.click(f.track_id, m)}
                    onOpen={() => onOpenClip(f.clip_id, f.t)}
                  />
                  <button
                    className="button--quiet face-pick__action"
                    disabled={busy}
                    title={`This face is not ${name}: take it off this person`}
                    onClick={() =>
                      void act(
                        { kind: "reject_face", track_id: f.track_id, person_id: c.person_id },
                        `Removed a face from ${name}.`,
                      )
                    }
                  >
                    Not them
                  </button>
                </li>
              ))}
            </ul>
          </>
        )}
      </section>

      <UndoBar
        last={last}
        error={error}
        onUndo={(id) => void act({ kind: "undo", audit_id: id }, "Undone.")}
        onDismiss={() => {
          setLast(null);
          setError(null);
        }}
      />

      {forgetting && (
        <ForgetDialog
          name={name}
          clips={c.clips}
          faces={page.faces.length}
          onCancel={() => setForgetting(false)}
          onForget={async (purge) => {
            setBusy(true);
            try {
              await api.forgetPerson(c.person_id, purge);
              onBack();
            } catch (e) {
              setError(String(e));
              setForgetting(false);
            } finally {
              setBusy(false);
            }
          }}
          busy={busy}
        />
      )}
    </div>
  );
}

function ForgetDialog({
  name,
  clips,
  faces,
  onCancel,
  onForget,
  busy,
}: {
  name: string;
  clips: number;
  faces: number;
  onCancel: () => void;
  onForget: (purge: boolean) => void;
  busy: boolean;
}) {
  const [purge, setPurge] = useState(false);
  const ref = useDialog<HTMLDivElement>(onCancel);
  return (
    <div className="dialog-scrim" onMouseDown={onCancel}>
      <div
        ref={ref}
        className="dialog dialog--danger"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="forget-title"
        aria-describedby="forget-what"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <h2 id="forget-title">Forget {name}?</h2>
        <p id="forget-what" className="dialog__lead">
          This deletes {name} from this computer for good. It can't be undone.
        </p>
        <dl className="dialog__facts">
          <dt>Deleted</dt>
          <dd>
            The name, {faces > 0 ? `${faces} face ${faces === 1 ? "picture" : "pictures"}, ` : ""}
            and their face and voice data (exemplars and the face and voice embeddings of every clip
            they are in).
          </dd>
          <dt>Kept</dt>
          <dd>
            The footage: {clips === 1 ? "the 1 clip" : `all ${clips} clips`} they are in{" "}
            {clips === 1 ? "stays" : "stay"}.
          </dd>
          <dt>Backups</dt>
          <dd>
            The next library backup won't have them. Older backup snapshots still do until they age
            out (up to 8 weeks), unless you delete them now.
          </dd>
        </dl>
        <label className="people__toggle dialog__option">
          <input type="checkbox" checked={purge} onChange={(e) => setPurge(e.target.checked)} />
          Also delete older backup snapshots now
        </label>
        <div className="dialog__actions">
          <button data-autofocus onClick={onCancel}>
            Cancel
          </button>
          <button className="button--danger-solid" disabled={busy} onClick={() => onForget(purge)}>
            {busy ? "Forgetting…" : `Forget ${name} forever`}
          </button>
        </div>
      </div>
    </div>
  );
}
