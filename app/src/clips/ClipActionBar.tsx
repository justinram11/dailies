// The selection action bar (Library grid, search results): "12 selected", Select all / none,
// and what can be done to the selected clips. Every batch action is one call to the service
// (one audit row, one Undo). The forms (tag, rate, collection, sequence, keep) open as a
// second row inside the bar, so they work the same in the grid and in the search panel.
import {
  useEffect,
  useId,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { api, type CollectionInfo, type SequenceInfo, type TagInfo } from "../api";
import { fmtBytes, plural } from "../format";
import { Icon } from "../settings/ui";
import type { ClipResult } from "./clipResult";
import { deleteResult } from "./clipResult";
import { DeleteDialog } from "./DeleteDialog";
import "./Clips.css";

type Pop = "tag" | "rate" | "collection" | "sequence" | "keep" | null;

interface Props {
  /** The selected clips that are shown: exactly what every action applies to. */
  ids: number[];
  /** How many clips are shown (Select all). */
  total: number;
  /** Of `ids`, the clips whose original is in the backup only. */
  evicted: number[];
  /** Of `ids`, the clips already kept on this computer ("Keep original"). */
  pinned?: number[];
  onAll: () => void;
  onNone: () => void;
  /** Refetch what is shown (after an action or an Undo). */
  onChanged: () => void;
  onResult: (r: ClipResult) => void;
  hint?: string;
}

export function ClipActionBar({
  ids,
  total,
  evicted,
  pinned = [],
  onAll,
  onNone,
  onChanged,
  onResult,
  hint = "Shift-click: a range · Ctrl-click: one more · Esc: clear",
}: Props) {
  const [pop, setPop] = useState<Pop>(null);
  const [busy, setBusy] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const n = ids.length;
  const clips = plural(n, "clip");

  const run = async (f: () => Promise<ClipResult>) => {
    setBusy(true);
    try {
      onResult(await f());
      setPop(null);
      onChanged();
    } catch (e) {
      onResult({ text: String(e).replace(/^Error:\s*/, ""), auditId: null, error: true });
    } finally {
      setBusy(false);
    }
  };

  const toggle = (p: Pop) => setPop((x) => (x === p ? null : p));
  const onKeyDown = (e: KeyboardEvent) => {
    // Esc closes an open form first; the page clears the selection on the next one.
    if (e.key === "Escape" && pop) {
      e.stopPropagation();
      e.preventDefault();
      setPop(null);
    }
  };

  return (
    <div className="clip-actions" onKeyDown={onKeyDown}>
      <div className="clip-actions__bar" role="toolbar" aria-label="Selected clips">
        <SelectionHead n={n} total={total} onAll={onAll} onNone={onNone} keys={hint} />
        <button aria-expanded={pop === "tag"} onClick={() => toggle("tag")} disabled={busy}>
          Tag…
        </button>
        <button aria-expanded={pop === "rate"} onClick={() => toggle("rate")} disabled={busy}>
          Rate…
        </button>
        <button
          aria-expanded={pop === "collection"}
          onClick={() => toggle("collection")}
          disabled={busy}
        >
          Add to collection…
        </button>
        <button
          aria-expanded={pop === "sequence"}
          onClick={() => toggle("sequence")}
          disabled={busy}
        >
          Add to sequence…
        </button>
        <button
          disabled={busy || evicted.length === 0}
          title={
            evicted.length === 0
              ? "The originals of the selected clips are all on this computer"
              : "Download the originals that are in the backup only"
          }
          onClick={() =>
            void run(async () => {
              const r = await api.downloadOriginals(evicted);
              const failed = r.failures.length ? ` ${r.failures.length} failed.` : "";
              return {
                text: `Downloaded ${plural(r.clips.length, "original")} (${fmtBytes(r.bytesDownloaded)}).${failed}`,
                auditId: null,
              };
            })
          }
        >
          Download original{evicted.length === 1 ? "" : "s"}
          {evicted.length > 0 ? ` (${evicted.length})` : ""}
        </button>
        <button aria-expanded={pop === "keep"} onClick={() => toggle("keep")} disabled={busy}>
          Keep original…
        </button>
        <span className="clip-actions__hint muted">{hint}</span>
        <button
          className="button--danger clip-actions__delete"
          onClick={() => {
            setPop(null);
            setDeleting(true);
          }}
          disabled={busy}
        >
          <Icon name="remove" size={14} /> Delete…
        </button>
      </div>
      {pop === "tag" && (
        <TagForm
          n={n}
          busy={busy}
          onSubmit={(names) =>
            void run(async () => {
              const o = await api.curate({ kind: "tag_many", clip_ids: ids, names });
              const what = names.map((x) => `“${x}”`).join(", ");
              return { text: `Tagged ${clips}: ${what}.`, auditId: o.audit_id };
            })
          }
        />
      )}
      {pop === "rate" && (
        <FormRow label={`Rate ${clips}`}>
          <span className="clip-actions__stars">
            {[1, 2, 3, 4, 5].map((r) => (
              <button
                key={r}
                className="curation__star is-on"
                aria-label={`${r} star${r > 1 ? "s" : ""}`}
                title={`Rate ${r}`}
                disabled={busy}
                data-autofocus={r === 1 ? true : undefined}
                onClick={() =>
                  void run(async () => {
                    const o = await api.curate({ kind: "rate_many", clip_ids: ids, rating: r });
                    return { text: `Rated ${clips} ${"★".repeat(r)}.`, auditId: o.audit_id };
                  })
                }
              >
                {"★".repeat(r)}
              </button>
            ))}
          </span>
          <button
            disabled={busy}
            onClick={() =>
              void run(async () => {
                const o = await api.curate({ kind: "rate_many", clip_ids: ids, rating: null });
                return { text: `Cleared the rating of ${clips}.`, auditId: o.audit_id };
              })
            }
          >
            Clear rating
          </button>
        </FormRow>
      )}
      {pop === "collection" && (
        <CollectionForm
          n={n}
          busy={busy}
          onAdd={(c) =>
            void run(async () => {
              const o =
                c.kind === "existing"
                  ? await api.curate({
                      kind: "add_many_to_collection",
                      clip_ids: ids,
                      collection_id: c.id,
                    })
                  : await api.curate({ kind: "new_collection_with", clip_ids: ids, name: c.name });
              return { text: `Added ${clips} to “${c.name}”.`, auditId: o.audit_id };
            })
          }
        />
      )}
      {pop === "sequence" && (
        <SequenceForm
          n={n}
          busy={busy}
          onAdd={(s) =>
            void run(async () => {
              let id = s.kind === "existing" ? s.id : null;
              if (id == null) {
                const made = await api.sequenceAct({ kind: "create", title: s.name });
                id = made.sequence_id;
                if (id == null) throw new Error("The sequence wasn't created.");
              }
              const o = await api.sequenceAct({ kind: "add_many", sequence_id: id, clip_ids: ids });
              return { text: `Added ${clips} to “${s.name}”.`, auditId: o.audit_id };
            })
          }
        />
      )}
      {pop === "keep" && (
        <FormRow
          label={`Originals of ${clips}: never remove them from this computer to free up space?${
            pinned.length ? ` (${pinned.length === n ? "all" : pinned.length} kept already)` : ""
          }`}
        >
          <button
            className="button--primary"
            disabled={busy}
            data-autofocus
            onClick={() =>
              void run(async () => {
                await api.setKeepLocal(ids, true);
                return {
                  text: `The originals of ${clips} stay on this computer.`,
                  auditId: null,
                };
              })
            }
          >
            Keep on this computer
          </button>
          <button
            disabled={busy}
            onClick={() =>
              void run(async () => {
                await api.setKeepLocal(ids, false);
                return {
                  text: `The originals of ${clips} may be removed to free up space once backed up.`,
                  auditId: null,
                };
              })
            }
          >
            Allow removing to free space
          </button>
        </FormRow>
      )}
      {deleting && (
        <DeleteDialog
          clipIds={ids}
          onClose={() => setDeleting(false)}
          onDone={(o, purge) => {
            onResult(deleteResult(o, purge));
            onChanged();
          }}
        />
      )}
    </div>
  );
}

/** The start of every selection bar: "5 selected ✕" as one pill (✕ clears, like Esc), then
 * Select all and a divider. `keys` (the mouse and key hint) is the count's tooltip, since
 * the written hint only shows when the bar is wide enough. */
export function SelectionHead({
  n,
  total,
  onAll,
  onNone,
  keys,
}: {
  n: number;
  total: number;
  onAll: () => void;
  onNone: () => void;
  keys?: string;
}) {
  return (
    <>
      <span className="clip-actions__sel">
        <span className="clip-actions__count tabular" aria-live="polite" title={keys}>
          {n} selected
        </span>
        <button
          className="clip-actions__clear"
          onClick={onNone}
          aria-label="Select none"
          title="Clear the selection (Esc)"
        >
          ✕
        </button>
      </span>
      <button className="button--quiet" onClick={onAll} disabled={total === 0 || n === total}>
        Select all{total > n ? ` (${total})` : ""}
      </button>
      <span className="clip-actions__sep" aria-hidden="true" />
    </>
  );
}

/** Focus the form's first control when it opens. */
function useFocusFirst<T extends HTMLElement>() {
  const ref = useRef<T>(null);
  useEffect(() => {
    const el = ref.current;
    (
      el?.querySelector<HTMLElement>("[data-autofocus]") ??
      el?.querySelector<HTMLElement>("input, select, button")
    )?.focus();
  }, []);
  return ref;
}

function FormRow({ label, children }: { label: string; children: ReactNode }) {
  const ref = useFocusFirst<HTMLDivElement>();
  return (
    <div ref={ref} className="clip-actions__form" role="group" aria-label={label}>
      <span className="clip-actions__label">{label}</span>
      {children}
    </div>
  );
}

function TagForm({
  n,
  busy,
  onSubmit,
}: {
  n: number;
  busy: boolean;
  onSubmit: (names: string[]) => void;
}) {
  const [names, setNames] = useState<string[]>([]);
  const [text, setText] = useState("");
  const [tags, setTags] = useState<TagInfo[]>([]);
  const ref = useFocusFirst<HTMLFormElement>();
  const listId = useId();
  useEffect(() => {
    void api.curationLists().then(
      (l) => setTags(l.all_tags),
      () => {},
    );
  }, []);
  const add = (raw: string) => {
    const more = raw
      .split(",")
      .map((x) => x.trim())
      .filter(Boolean);
    setNames((list) => {
      const out = [...list];
      for (const m of more)
        if (!out.some((x) => x.toLowerCase() === m.toLowerCase())) out.push(m.slice(0, 64));
      return out;
    });
  };
  const all = () => {
    const out = [...names];
    for (const m of text.split(",").map((x) => x.trim()))
      if (m && !out.some((x) => x.toLowerCase() === m.toLowerCase())) out.push(m);
    return out;
  };
  const submit = (e: FormEvent) => {
    e.preventDefault();
    // Enter with text adds it as a tag; Enter on an empty field tags the clips.
    if (text.trim()) {
      add(text);
      setText("");
      return;
    }
    if (names.length) onSubmit(names);
  };
  const ready = all();
  return (
    <form ref={ref} className="clip-actions__form" onSubmit={submit} aria-label="Tag the clips">
      <span className="clip-actions__label">Add tags to {plural(n, "clip")}</span>
      {names.length > 0 && (
        <ul className="curation__chips clip-actions__chips" aria-label="Tags to add">
          {names.map((t) => (
            <li key={t} className="chip curation__chip">
              {t}
              <button
                type="button"
                className="curation__remove"
                aria-label={`Don't add ${t}`}
                onClick={() => setNames((l) => l.filter((x) => x !== t))}
              >
                ×
              </button>
            </li>
          ))}
        </ul>
      )}
      <input
        value={text}
        onChange={(e) => setText(e.target.value)}
        placeholder={names.length ? "Another tag" : "Tag (Enter adds it)"}
        aria-label="Tag to add"
        list={listId}
        maxLength={64}
      />
      <datalist id={listId}>
        {tags.map((t) => (
          <option key={t.tag_id} value={t.name} />
        ))}
      </datalist>
      <button
        type="button"
        className="button--primary"
        disabled={busy || ready.length === 0}
        onClick={() => onSubmit(ready)}
      >
        Tag {plural(n, "clip")}
      </button>
    </form>
  );
}

type Target = { kind: "existing"; id: number; name: string } | { kind: "new"; name: string };

/** Pick an existing list or name a new one (collections and sequences). */
function PickOrNew({
  what,
  n,
  busy,
  options,
  loading,
  onAdd,
}: {
  what: string;
  n: number;
  busy: boolean;
  options: { id: number; name: string; note: string }[];
  loading: boolean;
  onAdd: (t: Target) => void;
}) {
  const [choice, setChoice] = useState<string>("");
  const [name, setName] = useState("");
  const ref = useFocusFirst<HTMLFormElement>();
  const isNew = choice === "new" || (!loading && options.length === 0);
  const picked = options.find((o) => String(o.id) === choice);
  const ok = isNew ? name.trim().length > 0 : !!picked;
  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (!ok) return;
    if (isNew) onAdd({ kind: "new", name: name.trim() });
    else if (picked) onAdd({ kind: "existing", id: picked.id, name: picked.name });
  };
  return (
    <form
      ref={ref}
      className="clip-actions__form"
      onSubmit={submit}
      aria-label={`Add to a ${what}`}
    >
      <span className="clip-actions__label">
        Add {plural(n, "clip")} to a {what}
      </span>
      <select
        value={isNew ? "new" : choice}
        onChange={(e) => setChoice(e.target.value)}
        aria-label={`${what[0]!.toUpperCase()}${what.slice(1)}`}
        disabled={loading}
      >
        {loading ? (
          <option value="">Loading…</option>
        ) : (
          <>
            {options.length > 0 && <option value="">Choose a {what}…</option>}
            {options.map((o) => (
              <option key={o.id} value={o.id}>
                {o.name} ({o.note})
              </option>
            ))}
            <option value="new">New {what}…</option>
          </>
        )}
      </select>
      {isNew && (
        <input
          value={name}
          onChange={(e) => setName(e.target.value)}
          placeholder={`Name of the new ${what}`}
          aria-label={`Name of the new ${what}`}
          maxLength={120}
          autoFocus
        />
      )}
      <button type="submit" className="button--primary" disabled={busy || !ok}>
        Add {plural(n, "clip")}
      </button>
    </form>
  );
}

function CollectionForm(p: { n: number; busy: boolean; onAdd: (t: Target) => void }) {
  const [cols, setCols] = useState<CollectionInfo[] | null>(null);
  useEffect(() => {
    void api.curationLists().then(
      (l) => setCols(l.all_collections.filter((c) => c.kind === "manual")),
      () => setCols([]),
    );
  }, []);
  return (
    <PickOrNew
      what="collection"
      {...p}
      loading={cols == null}
      options={(cols ?? []).map((c) => ({
        id: c.collection_id,
        name: c.name,
        note: plural(c.items, "clip"),
      }))}
    />
  );
}

function SequenceForm(p: { n: number; busy: boolean; onAdd: (t: Target) => void }) {
  const [seqs, setSeqs] = useState<SequenceInfo[] | null>(null);
  useEffect(() => {
    void api.sequences().then(setSeqs, () => setSeqs([]));
  }, []);
  return (
    <PickOrNew
      what="sequence"
      {...p}
      loading={seqs == null}
      options={(seqs ?? []).map((s) => ({
        id: s.sequence_id,
        name: s.title,
        note: plural(s.items, "item"),
      }))}
    />
  );
}
