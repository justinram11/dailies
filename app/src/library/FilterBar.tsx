// Grid filters (P3-T4). Person and has-speech stay disabled until Phase 4/6 produce data.
import type { ReactNode } from "react";
import type { ColorProfile } from "../api";
import { PROFILE_LABEL } from "../format";
import { EMPTY_FILTERS, isFiltered, type Filters } from "./filters";
import "./FilterBar.css";

interface Props {
  value: Filters;
  onChange: (f: Filters) => void;
  people: { id: number; name: string }[];
  speechKnown: boolean;
  shown: number;
  total: number;
  /** Extra controls at the end of the bar (Recently deleted). */
  children?: ReactNode;
}

const PROFILES: ColorProfile[] = ["dlog", "dlog2", "hlg", "rec709", "unknown"];

export function FilterBar({
  value: f,
  onChange,
  people,
  speechKnown,
  shown,
  total,
  children,
}: Props) {
  const set = (patch: Partial<Filters>) => onChange({ ...f, ...patch });
  return (
    <div className="filter-bar" role="toolbar" aria-label="Filters">
      <input
        type="search"
        placeholder="Search file names"
        aria-label="File name"
        value={f.text}
        onChange={(e) => set({ text: e.target.value })}
        className="filter-bar__text"
      />
      <label className="filter-bar__field">
        From
        <input type="date" value={f.from} onChange={(e) => set({ from: e.target.value })} />
      </label>
      <label className="filter-bar__field">
        To
        <input type="date" value={f.to} onChange={(e) => set({ to: e.target.value })} />
      </label>
      <div className="filter-bar__chips" role="group" aria-label="Colour profile">
        {PROFILES.map((p) => {
          const on = f.profiles.includes(p);
          return (
            <button
              key={p}
              aria-pressed={on}
              onClick={() =>
                set({ profiles: on ? f.profiles.filter((x) => x !== p) : [...f.profiles, p] })
              }
            >
              {PROFILE_LABEL[p]}
            </button>
          );
        })}
      </div>
      <select
        value={f.personId ?? ""}
        disabled={people.length === 0}
        title={people.length === 0 ? "People are recognised in a later phase" : undefined}
        onChange={(e) => set({ personId: e.target.value ? Number(e.target.value) : null })}
        aria-label="Person"
      >
        <option value="">Anyone</option>
        {people.map((p) => (
          <option key={p.id} value={p.id}>
            {p.name}
          </option>
        ))}
      </select>
      <select
        value={f.speech}
        disabled={!speechKnown}
        title={!speechKnown ? "Speech is detected once clips are transcribed (Phase 4)" : undefined}
        onChange={(e) => set({ speech: e.target.value as Filters["speech"] })}
        aria-label="Speech"
      >
        <option value="any">Speech: any</option>
        <option value="yes">Has speech</option>
        <option value="no">No speech</option>
      </select>
      <select
        value={f.backup}
        onChange={(e) => set({ backup: e.target.value as Filters["backup"] })}
        aria-label="Backup state"
      >
        <option value="any">Backup: any</option>
        <option value="backed_up">Backed up</option>
        <option value="not_backed_up">Not backed up</option>
      </select>
      {isFiltered(f) && (
        <button className="filter-bar__clear" onClick={() => onChange(EMPTY_FILTERS)}>
          Clear
        </button>
      )}
      <span className="filter-bar__count" aria-live="polite">
        {shown === total ? `${total} clips` : `${shown} of ${total} clips`}
      </span>
      {children}
    </div>
  );
}
