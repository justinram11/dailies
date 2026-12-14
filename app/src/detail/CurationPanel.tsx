// The user's own notes on a clip (P8-T3): star rating, tags and collections. Every change
// is audited and the last one can be undone here; MCP agents use the same functions.
// Search understands `tag:beach` and `rating:4`.
import { useCallback, useEffect, useState } from "react";
import { api, type CurateAction, type CurationView, type SequenceInfo } from "../api";
import { plural } from "../format";

interface Props {
  clipId: number;
  onError: (e: string | null) => void;
}

export function CurationPanel({ clipId, onError }: Props) {
  const [view, setView] = useState<CurationView | null>(null);
  const [tag, setTag] = useState("");
  const [newCollection, setNewCollection] = useState<string | null>(null);
  const [last, setLast] = useState<{ auditId: number; what: string } | null>(null);
  const [sequences, setSequences] = useState<SequenceInfo[]>([]);

  const load = useCallback(
    () =>
      api
        .clipCuration(clipId)
        .then(setView)
        .catch((e) => onError(String(e))),
    [clipId, onError],
  );
  // The parent remounts this per clip (`key`), so `last` never carries over.
  useEffect(() => {
    void load();
    void api.sequences().then(setSequences, () => {});
  }, [load]);

  const run = (action: CurateAction, what: string) =>
    api
      .curate(action)
      .then((o) => {
        setLast({ auditId: o.audit_id, what });
        onError(null);
        return load();
      })
      .catch((e) => onError(String(e)));

  const undo = () => {
    if (!last) return;
    api
      .undoChange(last.auditId)
      .then(() => {
        setLast(null);
        onError(null);
        return load();
      })
      .catch((e) => onError(String(e)));
  };

  const rating = view?.clip.rating ?? null;
  const inCols = new Set((view?.clip.collections ?? []).map(([id]) => id));
  const addable = (view?.all_collections ?? []).filter(
    (c) => c.kind === "manual" && !inCols.has(c.collection_id),
  );
  const addTag = () => {
    const name = tag.trim();
    if (!name) return;
    setTag("");
    void run({ kind: "tag", clip_id: clipId, name }, `Tagged “${name}”`);
  };

  return (
    <section className="panel-section curation" aria-label="Rating, tags and collections">
      <h3>Rating and tags</h3>
      <div className="curation__stars" role="group" aria-label="Rating">
        {[1, 2, 3, 4, 5].map((n) => (
          <button
            key={n}
            className={`curation__star${rating != null && n <= rating ? " is-on" : ""}`}
            aria-label={`${n} star${n > 1 ? "s" : ""}`}
            aria-pressed={rating === n}
            title={rating === n ? "Clear the rating" : `Rate ${n}`}
            onClick={() =>
              void run(
                { kind: "rate", clip_id: clipId, rating: rating === n ? null : n },
                rating === n ? "Cleared the rating" : `Rated ${n}`,
              )
            }
          >
            ★
          </button>
        ))}
      </div>
      <ul className="curation__chips" aria-label="Tags">
        {(view?.clip.tags ?? []).map((t) => (
          <li key={t} className="chip curation__chip">
            {t}
            <button
              className="curation__remove"
              aria-label={`Remove tag ${t}`}
              onClick={() =>
                void run({ kind: "untag", clip_id: clipId, name: t }, `Removed “${t}”`)
              }
            >
              ×
            </button>
          </li>
        ))}
      </ul>
      <form
        className="curation__add"
        onSubmit={(e) => {
          e.preventDefault();
          addTag();
        }}
      >
        <input
          value={tag}
          onChange={(e) => setTag(e.target.value)}
          placeholder="Add a tag"
          aria-label="Add a tag"
          list={`tags-${clipId}`}
          maxLength={64}
        />
        <datalist id={`tags-${clipId}`}>
          {(view?.all_tags ?? []).map((t) => (
            <option key={t.tag_id} value={t.name} />
          ))}
        </datalist>
      </form>
      <h3 className="curation__sub">Collections</h3>
      <ul className="curation__chips" aria-label="Collections">
        {(view?.clip.collections ?? []).map(([id, name]) => (
          <li key={id} className="chip curation__chip">
            {name}
            <button
              className="curation__remove"
              aria-label={`Remove from ${name}`}
              onClick={() =>
                void run(
                  { kind: "remove_from_collection", clip_id: clipId, collection_id: id },
                  `Removed from “${name}”`,
                )
              }
            >
              ×
            </button>
          </li>
        ))}
      </ul>
      {newCollection == null ? (
        <select
          className="curation__add"
          value=""
          aria-label="Add to a collection"
          onChange={(e) => {
            const v = e.target.value;
            if (v === "new") setNewCollection("");
            else if (v) {
              const c = addable.find((x) => String(x.collection_id) === v);
              void run(
                { kind: "add_to_collection", clip_id: clipId, collection_id: Number(v) },
                `Added to “${c?.name ?? ""}”`,
              );
            }
          }}
        >
          <option value="">Add to a collection…</option>
          {addable.map((c) => (
            <option key={c.collection_id} value={c.collection_id}>
              {c.name}
            </option>
          ))}
          <option value="new">New collection…</option>
        </select>
      ) : (
        <form
          className="curation__add"
          onSubmit={(e) => {
            e.preventDefault();
            const name = newCollection.trim();
            setNewCollection(null);
            if (name)
              void run({ kind: "new_collection", clip_id: clipId, name }, `Added to new “${name}”`);
          }}
        >
          <input
            autoFocus
            value={newCollection}
            onChange={(e) => setNewCollection(e.target.value)}
            onKeyDown={(e) => e.key === "Escape" && setNewCollection(null)}
            placeholder="Collection name"
            aria-label="New collection name"
            maxLength={64}
          />
        </form>
      )}
      <h3 className="curation__sub">Sequences</h3>
      <select
        className="curation__add"
        value=""
        aria-label="Add to a sequence"
        onChange={(e) => {
          const sid = Number(e.target.value);
          const sq = sequences.find((x) => x.sequence_id === sid);
          if (!sq) return;
          api
            .sequenceAct({ kind: "add", sequence_id: sid, clip_id: clipId })
            .then((o) => {
              setLast({ auditId: o.audit_id, what: `Added to “${sq.title}”` });
              onError(null);
              return api.sequences().then(setSequences);
            })
            .catch((err) => onError(String(err)));
        }}
      >
        <option value="">
          {sequences.length
            ? "Add the whole clip to a sequence…"
            : "No sequences yet (Sequences tab)"}
        </option>
        {sequences.map((q) => (
          <option key={q.sequence_id} value={q.sequence_id}>
            {q.title} ({q.items === 0 ? "empty" : plural(q.items, "item")})
          </option>
        ))}
      </select>
      {last && (
        <p className="curation__undo muted" role="status">
          {last.what}.{" "}
          <button className="link-button" onClick={undo}>
            Undo
          </button>
        </p>
      )}
    </section>
  );
}
