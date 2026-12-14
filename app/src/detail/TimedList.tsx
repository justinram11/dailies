// A list of time ranges (transcript lines, scenes) that seeks the viewer on click and marks
// the row under the playhead. A row is its start time, an optional thumbnail and its text.
import type { ReactNode } from "react";
import { fmtTimecode } from "../format";

interface Row {
  t0: number;
  t1: number;
  label: ReactNode;
  /** A picture for the row (a scene's frame), between the time and the text. */
  thumb?: ReactNode;
}

interface Props {
  title: string;
  empty: string;
  rows: Row[];
  now: number;
  onSeek: (t: number) => void;
}

export function TimedList({ title, empty, rows, now, onSeek }: Props) {
  return (
    <section className="panel-section timed-list">
      <h3>{title}</h3>
      {rows.length === 0 ? (
        <p className="muted">{empty}</p>
      ) : (
        <ol className="timed-list__rows">
          {rows.map((r, i) => (
            <li key={i}>
              <button
                className="timed-list__row"
                aria-current={now >= r.t0 && now < r.t1 ? "true" : undefined}
                onClick={() => onSeek(r.t0)}
              >
                <span className="timed-list__time">{fmtTimecode(r.t0)}</span>
                {r.thumb && <span className="timed-list__thumb">{r.thumb}</span>}
                <span className="timed-list__label">{r.label}</span>
              </button>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}
