// People (P6-T4): named people, unnamed face and voice groups sorted by how often they
// appear, the face–voice link questions and the operator suggestion. Name a group once and
// the name follows that face (or voice) everywhere; merge, split, "not a person", hide and
// every other change can be undone (the bar under the title, and "Recent changes").
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  api,
  audioUrl,
  type ActionRow,
  type FaceGroup,
  type FaceRef,
  type LinkQuestion,
  type PeopleAction,
  type PeopleOverview,
  type VoiceGroup,
} from "../api";
import { useMedia } from "../media";
import { Avatar, FaceImg, NameForm, SourceTag, UndoBar, type LastAction } from "./Face";
import { PickFace, SelectBar } from "./FacePicker";
import { ignoreAction, splitAction } from "./selection";
import { useFaceSelection } from "./useFaceSelection";
import { fmtDateSpan } from "./format";
import { useDialog } from "./useDialog";
import "./People.css";

interface Props {
  onPerson: (id: number) => void;
  onOpenClip: (clipId: number, t?: number) => void;
}

/** Plays `[t0, t1]` of a clip's kept audio. One sample at a time. */
function useSample() {
  const { access } = useMedia();
  const audio = useRef<HTMLAudioElement | null>(null);
  const [playing, setPlaying] = useState<number | null>(null);
  const stop = useCallback(() => {
    audio.current?.pause();
    setPlaying(null);
  }, []);
  const play = useCallback(
    (key: number, clipId: number, t0: number, t1: number) => {
      if (!access) return;
      audio.current?.pause();
      const a = new Audio(audioUrl(access, clipId));
      a.crossOrigin = "anonymous";
      audio.current = a;
      a.addEventListener("loadedmetadata", () => {
        a.currentTime = Math.max(0, t0 - 0.2);
        void a.play().catch(() => setPlaying(null));
      });
      a.addEventListener("timeupdate", () => {
        if (a.currentTime >= t1 + 0.2) {
          a.pause();
          setPlaying(null);
        }
      });
      a.addEventListener("ended", () => setPlaying(null));
      setPlaying(key);
    },
    [access],
  );
  useEffect(() => () => audio.current?.pause(), []);
  return { play, stop, playing };
}

function PlayButton({
  sample,
  id,
  s,
}: {
  sample: ReturnType<typeof useSample>;
  id: number;
  s: VoiceGroup["sample"];
}) {
  if (!s) return <span className="muted">No sample</span>;
  const on = sample.playing === id;
  return (
    <button
      className="people__play"
      aria-pressed={on}
      onClick={() => (on ? sample.stop() : sample.play(id, s.clip_id, s.t0, s.t1))}
      title="Play a sample of this voice"
    >
      <span aria-hidden="true">{on ? "■" : "▶"}</span> {on ? "Stop" : "Play voice"}
    </button>
  );
}

export function PeoplePage({ onPerson, onOpenClip }: Props) {
  const [data, setData] = useState<PeopleOverview | null>(null);
  const [history, setHistory] = useState<ActionRow[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [last, setLast] = useState<LastAction | null>(null);
  const [showOneOff, setShowOneOff] = useState(false);
  // The group whose faces are open (by id: the dialog always shows its latest faces).
  const [open, setOpen] = useState<number | null>(null);
  // Groups changed in the dialog stay on the page even when they shrink to a "stranger
  // seen once" (a face left alone after the others were removed must not vanish).
  const [kept, setKept] = useState<ReadonlySet<number>>(new Set());
  const [dismissed, setDismissed] = useState<Set<string>>(new Set());
  const sample = useSample();

  const load = useCallback(async () => {
    try {
      const [o, h] = await Promise.all([api.peopleOverview(), api.peopleHistory(20)]);
      setData(o);
      setHistory(h);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    void (async () => {
      await load();
    })();
  }, [load]);

  // New faces and voices arrive as the stages finish.
  useEffect(() => {
    const sub = api.onJobEvent((ev) => {
      if (ev.state === "done" && (ev.kind === "people" || ev.kind === "voices")) void load();
    });
    return () => {
      void sub.then((f) => f());
    };
  }, [load]);

  const act = useCallback(
    async (action: PeopleAction, text: string): Promise<boolean> => {
      setBusy(true);
      try {
        const r = await api.peopleAction(action);
        setLast({ text, auditId: action.kind === "undo" ? null : r.audit_id });
        setError(null);
        await load();
        return true;
      } catch (e) {
        setError(String(e));
        return false;
      } finally {
        setBusy(false);
      }
    },
    [load],
  );

  const closeGroup = useCallback(() => setOpen(null), []);
  const known = useMemo(
    () => (data?.people ?? []).map((p) => ({ id: p.person_id, name: p.name })),
    [data],
  );
  const faceGroups = useMemo(
    () =>
      (data?.face_clusters ?? []).filter(
        (g) => showOneOff || g.clips > 1 || g.tracks > 2 || kept.has(g.cluster_id),
      ),
    [data, showOneOff, kept],
  );
  const oneOff = (data?.face_clusters.length ?? 0) - faceGroups.length;
  const faceOf = (cluster: number): FaceRef | null =>
    data?.face_clusters.find((g) => g.cluster_id === cluster)?.faces[0] ?? null;
  const voiceOf = (cluster: number) => data?.voice_clusters.find((v) => v.cluster_id === cluster);
  const questions = (data?.questions ?? []).filter(
    (q) => !dismissed.has(`${q.face_cluster_id}:${q.voice_cluster_id}`),
  );
  const showOperator = !!data?.operator && !dismissed.has("operator");
  const asking = questions.length + (showOperator ? 1 : 0);
  const nothingYet =
    !!data &&
    asking === 0 &&
    data.people.length === 0 &&
    data.face_clusters.length === 0 &&
    data.voice_clusters.length === 0;
  const nameTarget = (v: { personId?: number; name?: string }) =>
    v.personId != null ? { person_id: v.personId } : { name: v.name };
  const who = (v: { personId?: number; name?: string }) =>
    v.name ?? known.find((k) => k.id === v.personId)?.name ?? "them";

  if (!data && !error) {
    return (
      <div className="people" aria-busy="true">
        <div className="people__head">
          <h1>People</h1>
        </div>
        <div className="people__grid people__grid--people people__loading">
          {Array.from({ length: 6 }, (_, i) => (
            <div key={i} className="skeleton people__skeleton" />
          ))}
        </div>
      </div>
    );
  }

  return (
    <div className="people">
      <div className="people__head">
        <h1>People</h1>
        {data && (
          <span className="muted">
            {data.people.length} named · {data.face_clusters.length} unnamed face{" "}
            {data.face_clusters.length === 1 ? "group" : "groups"} · {data.voice_clusters.length}{" "}
            unnamed {data.voice_clusters.length === 1 ? "voice" : "voices"}
          </span>
        )}
      </div>

      {nothingYet && (
        <div className="empty-state people__empty">
          <p className="empty-state__title">No people yet</p>
          <p className="empty-state__hint">
            Faces and voices are found as clips are processed, then grouped here for you to name.
            This page fills in on its own.
          </p>
          {data && data.unclustered_faces > 0 && (
            <p className="empty-state__hint">
              {data.unclustered_faces} {data.unclustered_faces === 1 ? "face" : "faces"} found so
              far, waiting to be grouped.
            </p>
          )}
        </div>
      )}

      {asking > 0 && (
        <section className="people__section people__section--ask" aria-label="Questions">
          <div className="people__section-head">
            <h2 className="people__label">
              Questions <span className="people__count">{asking}</span>
            </h2>
            <span className="people__section-note">
              One answer here names a face or a voice in every clip.
            </span>
          </div>
          {showOperator && data?.operator && (
            <OperatorQuestion
              group={voiceOf(data.operator.cluster_id)}
              sample={sample}
              busy={busy}
              onYes={(name) =>
                void act(
                  { kind: "enrol_operator", voice_cluster_id: data.operator!.cluster_id, name },
                  `Enrolled ${name} as the camera operator: their voice is never linked to anyone on screen.`,
                )
              }
              onNo={() => setDismissed(new Set([...dismissed, "operator"]))}
            />
          )}
          {questions.map((q) => (
            <LinkCard
              key={`${q.face_cluster_id}:${q.voice_cluster_id}`}
              q={q}
              face={faceOf(q.face_cluster_id)}
              voice={voiceOf(q.voice_cluster_id)}
              sample={sample}
              busy={busy}
              onOpenClip={onOpenClip}
              onConfirm={(name) =>
                void act(
                  {
                    kind: "confirm_link",
                    face_cluster_id: q.face_cluster_id,
                    voice_cluster_id: q.voice_cluster_id,
                    name,
                  },
                  "Linked: that face and that voice are one person now.",
                )
              }
              onReject={() =>
                void act(
                  {
                    kind: "reject_link",
                    face_cluster_id: q.face_cluster_id,
                    voice_cluster_id: q.voice_cluster_id,
                  },
                  "Noted: not the same person. This won't be asked again.",
                )
              }
              onLater={() =>
                setDismissed(new Set([...dismissed, `${q.face_cluster_id}:${q.voice_cluster_id}`]))
              }
            />
          ))}
        </section>
      )}

      {!nothingYet && (
        <>
          <section className="people__section">
            <h2 className="people__label">
              Named{" "}
              {data && data.people.length > 0 && (
                <span className="people__count">{data.people.length}</span>
              )}
            </h2>
            {data && data.people.length > 0 ? (
              <ul className="people__grid people__grid--people">
                {data.people.map((p) => (
                  <li key={p.person_id}>
                    <button className="person-card" onClick={() => onPerson(p.person_id)}>
                      <Avatar name={p.name} face={p.cover} size={72} />
                      <span className="person-card__name">
                        {p.name ?? `Person ${p.person_id}`}
                        {p.is_operator && <span className="badge badge--quiet">Operator</span>}
                      </span>
                      <SourceTag source={p.source} />
                      <span className="person-card__meta">
                        {p.clips} {p.clips === 1 ? "clip" : "clips"}
                      </span>
                      {p.first_date && (
                        <span className="person-card__meta">
                          {fmtDateSpan(p.first_date, p.last_date)}
                        </span>
                      )}
                    </button>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="empty-state__hint">
                Nobody is named yet. Name a face or a voice below once; the name then follows them
                through every clip, past and future.
              </p>
            )}
          </section>

          <section className="people__section">
            <div className="people__section-head">
              <h2 className="people__label">
                Faces to name{" "}
                {faceGroups.length > 0 && (
                  <span className="people__count">{faceGroups.length}</span>
                )}
              </h2>
              {oneOff > 0 && (
                <label className="people__toggle">
                  <input
                    type="checkbox"
                    checked={showOneOff}
                    onChange={(e) => setShowOneOff(e.target.checked)}
                  />
                  Show strangers seen once ({oneOff})
                </label>
              )}
            </div>
            {faceGroups.length > 0 ? (
              <ul className="people__grid">
                {faceGroups.map((g) => (
                  <li key={g.cluster_id} className="group-card">
                    <button
                      className="group-card__mosaic"
                      onClick={() => setOpen(g.cluster_id)}
                      data-n={Math.min(g.faces.length, 5)}
                      aria-label={`Review the ${g.tracks} faces in this group`}
                      title="Review these faces (remove wrong ones, not a person)"
                    >
                      {g.faces.slice(0, 5).map((f, i) => (
                        <FaceImg key={f.track_id} face={f} size={i === 0 ? 96 : 46} />
                      ))}
                      {g.tracks > 5 && (
                        <span className="group-card__more" aria-hidden="true">
                          +{g.tracks - 5}
                        </span>
                      )}
                    </button>
                    <div className="group-card__body">
                      <span className="group-card__meta">
                        {g.tracks} {g.tracks === 1 ? "appearance" : "appearances"} in {g.clips}{" "}
                        {g.clips === 1 ? "clip" : "clips"}
                        {g.suspect_tracks > 0 && ` · ${g.suspect_tracks} on a screen or photo`}
                      </span>
                      {g.suggestion && g.suggestion.name && (
                        <span className="group-card__suggest">
                          <span>
                            Looks like <b>{g.suggestion.name}</b>
                          </span>
                          <button
                            className="button--primary"
                            disabled={busy}
                            onClick={() =>
                              void act(
                                {
                                  kind: "name_face_cluster",
                                  cluster_id: g.cluster_id,
                                  person_id: g.suggestion!.person_id,
                                },
                                `Named ${g.suggestion!.name}.`,
                              )
                            }
                          >
                            Yes
                          </button>
                        </span>
                      )}
                      <NameForm
                        known={known}
                        busy={busy}
                        onName={(v) =>
                          void act(
                            {
                              kind: "name_face_cluster",
                              cluster_id: g.cluster_id,
                              ...nameTarget(v),
                            },
                            `Named ${who(v)}: every face in this group, and new ones like it.`,
                          )
                        }
                      />
                      <div className="group-card__actions">
                        <MergeSelect
                          label="Merge into…"
                          options={faceGroups
                            .filter((o) => o.cluster_id !== g.cluster_id)
                            .map((o) => ({
                              value: o.cluster_id,
                              label: `Group of ${o.tracks} (${o.clips} clips)`,
                            }))}
                          onPick={(keep) =>
                            void act(
                              { kind: "merge_face_clusters", keep, other: g.cluster_id },
                              "Merged two face groups.",
                            )
                          }
                        />
                        <button
                          className="button--quiet"
                          disabled={busy}
                          title="A poster, a statue, a face on a screen: never named"
                          onClick={() =>
                            void act(
                              { kind: "ignore_faces", cluster_id: g.cluster_id, ignored: true },
                              "Marked as not a person: these faces (and look-alikes) are never named.",
                            )
                          }
                        >
                          Not a person
                        </button>
                        <button
                          className="button--quiet"
                          disabled={busy}
                          title="Take this group off the page without deciding"
                          onClick={() =>
                            void act(
                              { kind: "hide_face_cluster", cluster_id: g.cluster_id, hidden: true },
                              "Hidden from this page.",
                            )
                          }
                        >
                          Hide
                        </button>
                      </div>
                    </div>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="empty-state__hint">
                {data && data.face_clusters.length === 0
                  ? "No unnamed faces. Faces are found as clips are processed."
                  : "Only strangers seen once are left (tick the box above to see them)."}
              </p>
            )}
            {data && (data.small_faces > 0 || data.hidden_clusters + data.ignored_clusters > 0) && (
              <p className="muted people__foot">
                {data.small_faces > 0 &&
                  `${data.small_faces} faces were too small to recognise (under 32 px). `}
                {data.hidden_clusters > 0 && `${data.hidden_clusters} hidden. `}
                {data.ignored_clusters > 0 && `${data.ignored_clusters} marked not a person.`}
              </p>
            )}
          </section>

          <section className="people__section">
            <h2 className="people__label">
              Voices to name{" "}
              {data && data.voice_clusters.length > 0 && (
                <span className="people__count">{data.voice_clusters.length}</span>
              )}
            </h2>
            {data && data.voice_clusters.length > 0 ? (
              <ul className="people__grid">
                {data.voice_clusters.map((v) => (
                  <li key={v.cluster_id} className="group-card group-card--voice">
                    <div className="group-card__body">
                      <span className="group-card__meta">
                        <PlayButton sample={sample} id={v.cluster_id} s={v.sample} />
                        <span>
                          {v.clips} {v.clips === 1 ? "clip" : "clips"} · {v.speech_s.toFixed(0)} s
                          of speech
                          {v.close_mic_share > 0.5 && " · on a DJI Mic"}
                        </span>
                      </span>
                      <NameForm
                        known={known}
                        busy={busy}
                        placeholder="Whose voice?"
                        onName={(n) =>
                          void act(
                            {
                              kind: "name_voice_cluster",
                              cluster_id: v.cluster_id,
                              ...nameTarget(n),
                            },
                            `Named the voice ${who(n)}.`,
                          )
                        }
                      />
                      <div className="group-card__actions">
                        <MergeSelect
                          label="Same voice as…"
                          options={data.voice_clusters
                            .filter((o) => o.cluster_id !== v.cluster_id)
                            .map((o) => ({
                              value: o.cluster_id,
                              label: `Voice in ${o.clips} clips (${o.speech_s.toFixed(0)} s)`,
                            }))}
                          onPick={(keep) =>
                            void act(
                              { kind: "merge_voice_clusters", keep, other: v.cluster_id },
                              "Merged two voices.",
                            )
                          }
                        />
                      </div>
                    </div>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="empty-state__hint">No unnamed voices.</p>
            )}
          </section>
        </>
      )}

      {history.length > 0 && (
        <section className="people__section">
          <h2 className="people__label">Recent changes</h2>
          <ul className="people__history">
            {history.map((h) => (
              <li key={h.audit_id} className={h.undone ? "is-undone" : undefined}>
                <span>{h.summary}</span>
                <span className="muted tabular">
                  {new Date(h.at).toLocaleString(undefined, {
                    day: "numeric",
                    month: "short",
                    hour: "2-digit",
                    minute: "2-digit",
                  })}
                  {h.actor === "mcp" && " · by an agent"}
                </span>
                {h.undoable ? (
                  <button
                    className="button--quiet"
                    disabled={busy}
                    onClick={() => void act({ kind: "undo", audit_id: h.audit_id }, "Undone.")}
                  >
                    Undo
                  </button>
                ) : (
                  <span className="muted">{h.undone ? "Undone" : ""}</span>
                )}
              </li>
            ))}
          </ul>
        </section>
      )}

      {data && <p className="people__notice">{data.notice}</p>}

      <UndoBar
        last={last}
        error={error}
        onUndo={(id) => void act({ kind: "undo", audit_id: id }, "Undone.")}
        onDismiss={() => {
          setLast(null);
          setError(null);
        }}
      />

      {open != null && (
        <GroupDialog
          clusterId={open}
          group={data?.face_clusters.find((g) => g.cluster_id === open)}
          version={data}
          busy={busy}
          last={last}
          error={error}
          onClose={closeGroup}
          onAct={(a, text) => {
            setKept((k) => new Set(k).add(open));
            return act(a, text);
          }}
          onUndo={(id) => void act({ kind: "undo", audit_id: id }, "Undone.")}
        />
      )}
    </div>
  );
}

function MergeSelect({
  label,
  options,
  onPick,
}: {
  label: string;
  options: { value: number; label: string }[];
  onPick: (v: number) => void;
}) {
  if (options.length === 0) return null;
  return (
    <select
      aria-label={label}
      value=""
      onChange={(e) => {
        const v = Number(e.target.value);
        if (v) onPick(v);
      }}
    >
      <option value="">{label}</option>
      {options.map((o) => (
        <option key={o.value} value={o.value}>
          {o.label}
        </option>
      ))}
    </select>
  );
}

function OperatorQuestion({
  group,
  sample,
  busy,
  onYes,
  onNo,
}: {
  group: VoiceGroup | undefined;
  sample: ReturnType<typeof useSample>;
  busy: boolean;
  onYes: (name: string) => void;
  onNo: () => void;
}) {
  const [name, setName] = useState("Me");
  return (
    <div className="question">
      <span className="face face--initials question__glyph" aria-hidden="true">
        <svg viewBox="0 0 16 16" width="22" height="22">
          <path d="M2 6h3l4-3v10l-4-3H2z" fill="currentColor" />
          <path d="M11.5 5.5a3.5 3.5 0 010 5" fill="none" stroke="currentColor" strokeWidth="1.4" />
        </svg>
      </span>
      <div className="question__text">
        <b>Is this you behind the camera?</b>
        <span className="muted">
          The most frequent voice, close to the camera and rarely matched to a face. Enrolling the
          operator keeps their voice from being linked to whoever they film.
        </span>
      </div>
      <form
        className="name-form question__actions"
        onSubmit={(e) => {
          e.preventDefault();
          if (name.trim()) onYes(name.trim());
        }}
      >
        {group && <PlayButton sample={sample} id={-group.cluster_id} s={group.sample} />}
        <input
          type="text"
          value={name}
          aria-label="Your name"
          onChange={(e) => setName(e.target.value)}
        />
        <button type="submit" className="button--primary" disabled={busy || !name.trim()}>
          Yes, that's me
        </button>
        <button type="button" className="button--quiet" onClick={onNo}>
          Not now
        </button>
      </form>
    </div>
  );
}

function LinkCard({
  q,
  face,
  voice,
  sample,
  busy,
  onOpenClip,
  onConfirm,
  onReject,
  onLater,
}: {
  q: LinkQuestion;
  face: FaceRef | null;
  voice: VoiceGroup | undefined;
  sample: ReturnType<typeof useSample>;
  busy: boolean;
  onOpenClip: (clipId: number, t?: number) => void;
  onConfirm: (name?: string) => void;
  onReject: () => void;
  onLater: () => void;
}) {
  const [name, setName] = useState("");
  const named = q.face_person?.name ?? q.voice_person?.name ?? null;
  const conflict = q.state === "conflict";
  return (
    <div className={`question${conflict ? " question--conflict" : ""}`}>
      <Avatar name={q.face_person?.name ?? null} face={face} size={56} />
      <div className="question__text">
        <b>
          {conflict
            ? "Which face is this voice?"
            : named
              ? `Is this voice ${named}'s?`
              : "Are this face and this voice the same person?"}
        </b>
        <span className="muted">{q.why}</span>
        <button className="link-button" onClick={() => onOpenClip(q.example_clip, q.example_t)}>
          See an example
        </button>
      </div>
      {!conflict && (
        <form
          className="name-form question__actions"
          onSubmit={(e) => {
            e.preventDefault();
            onConfirm(named ? undefined : name.trim() || undefined);
          }}
        >
          {voice && <PlayButton sample={sample} id={voice.cluster_id} s={voice.sample} />}
          {!named && (
            <input
              type="text"
              value={name}
              placeholder="Name…"
              aria-label="Name"
              onChange={(e) => setName(e.target.value)}
            />
          )}
          <button
            type="submit"
            className="button--primary"
            disabled={busy || (!named && !name.trim())}
            title={!named && !name.trim() ? "Type their name first" : undefined}
          >
            Same person
          </button>
          <button type="button" disabled={busy} onClick={onReject}>
            Not the same
          </button>
          <button type="button" className="button--quiet" onClick={onLater}>
            Later
          </button>
        </form>
      )}
      {conflict && (
        <div className="name-form question__actions">
          {voice && <PlayButton sample={sample} id={voice.cluster_id} s={voice.sample} />}
          <button type="button" disabled={busy} onClick={onReject}>
            Not this face
          </button>
          <button type="button" className="button--quiet" onClick={onLater}>
            Later
          </button>
        </div>
      )}
    </div>
  );
}

/** Every face of a group: select the wrong ones (click, Shift-click for a range, Ctrl-click
 * to add or remove one) and remove them from the group or mark them not a person. Stays open
 * after an action and shows what is left, so the result is plain; closes when the group is
 * gone. The selection is by track id and pruned to the faces shown after every refetch. */
function GroupDialog({
  clusterId,
  group,
  version,
  busy,
  last,
  error,
  onClose,
  onAct,
  onUndo,
}: {
  clusterId: number;
  /** The group in the latest overview (undefined once it is gone or hidden). */
  group: FaceGroup | undefined;
  /** Changes after every reload: the faces are fetched again. */
  version: unknown;
  busy: boolean;
  last: LastAction | null;
  error: string | null;
  onClose: () => void;
  onAct: (a: PeopleAction, text: string) => Promise<boolean>;
  onUndo: (auditId: number) => void;
}) {
  const [faces, setFaces] = useState<FaceRef[] | null>(null);
  const [acted, setActed] = useState(false);
  useEffect(() => {
    let live = true;
    api
      .faceCluster(clusterId)
      .then((f) => {
        if (live) setFaces(f);
      })
      .catch(() => {
        if (live) setFaces([]);
      });
    return () => {
      live = false;
    };
  }, [clusterId, version]);
  const shown = useMemo(() => faces ?? group?.faces ?? [], [faces, group]);
  const order = useMemo(() => shown.map((f) => f.track_id), [shown]);
  const pick = useFaceSelection(order);
  const n = pick.ids.length;
  // Esc clears a selection first, then closes.
  const ref = useDialog<HTMLDivElement>(n ? pick.clear : onClose);
  useEffect(() => {
    if (faces && faces.length === 0) onClose();
  }, [faces, onClose]);
  // Actions wait for the full list (the overview only carries a few faces).
  const split = faces ? splitAction(clusterId, pick.sel, order) : null;
  const ignore = faces ? ignoreAction(pick.sel, order) : null;
  const run = async (a: PeopleAction | null, text: string) => {
    if (!a) return;
    if (await onAct(a, text)) {
      pick.clear();
      setActed(true);
    }
  };
  const faceWord = (k: number) => (k === 1 ? "1 face" : `${k} faces`);
  return (
    <div className="dialog-scrim" onMouseDown={onClose}>
      <div
        ref={ref}
        className="dialog"
        role="dialog"
        aria-modal="true"
        aria-label="Faces in this group"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="dialog__head">
          <h2>
            {group?.person_name ?? "Faces in this group"}{" "}
            {faces && <span className="people__count">{faces.length}</span>}
          </h2>
          <button
            className="button--quiet"
            onClick={onClose}
            aria-label="Close"
            title="Close (Esc)"
          >
            ✕
          </button>
        </div>
        <p className="muted">
          Select the faces that don&apos;t belong here. Removing them moves them to a group of their
          own (and off this person, if it has a name); &ldquo;not a person&rdquo; takes them off the
          People page.
        </p>
        <SelectBar count={n} total={order.length} onAll={pick.all} onNone={pick.clear} />
        <ul className="dialog__faces">
          {shown.map((f) => (
            <li key={f.track_id}>
              <PickFace
                face={f}
                on={pick.has(f.track_id)}
                label={`Face in clip ${f.clip_id}`}
                onPick={(m) => pick.click(f.track_id, m)}
              />
            </li>
          ))}
        </ul>
        {(error || (acted && last)) && (
          <p className={`dialog__result${error ? " dialog__result--error" : ""}`} role="status">
            <span>{error ?? last?.text}</span>
            {!error && last?.auditId != null && (
              <button
                className="button--quiet"
                disabled={busy}
                onClick={() => onUndo(last.auditId!)}
              >
                Undo
              </button>
            )}
          </p>
        )}
        <div className="dialog__actions">
          <button
            disabled={busy || !split}
            title={
              n > 0 && n >= order.length
                ? "That would empty the group: use “not a person”, or merge it instead"
                : undefined
            }
            onClick={() =>
              void run(split, `Moved ${faceWord(n)} out of this group into a group of their own.`)
            }
          >
            Remove selected from group
          </button>
          <button
            disabled={busy || !ignore}
            onClick={() =>
              void run(ignore, `Marked ${faceWord(n)} as not a person: off the People page.`)
            }
          >
            Selected are not a person
          </button>
          <button className="button--quiet" onClick={onClose}>
            Done
          </button>
        </div>
      </div>
    </div>
  );
}
