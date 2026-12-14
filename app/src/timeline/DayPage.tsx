// Days view (P3-T5): list of days on the left, the selected day's timeline on the right.
// Up/Down (or Left/Right) in the list change the day.
import { useEffect, useMemo, useState } from "react";
import { api, type DayView, type LibraryClip } from "../api";
import { fmtDate, fmtDateShort, fmtDuration } from "../format";
import { groupByDay } from "../library/gridLayout";
import { DayTimeline } from "./DayTimeline";
import "./DayPage.css";

interface Props {
  clips: LibraryClip[] | null;
  date: string | null;
  onDate: (date: string) => void;
  onOpen: (clip: LibraryClip, t?: number, list?: LibraryClip[]) => void;
}

export function DayPage({ clips, date, onDate, onOpen }: Props) {
  const days = useMemo(() => groupByDay(clips ?? []), [clips]);
  const current = date ?? days[0]?.date ?? null;
  const [view, setView] = useState<DayView | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!current) return;
    let cancelled = false;
    api
      .dayView(current)
      .then((v) => {
        if (!cancelled) {
          setView(v);
          setError(null);
        }
      })
      .catch((e) => !cancelled && setError(String(e)));
    return () => {
      cancelled = true;
    };
  }, [current, clips]);

  const move = (d: number) => {
    const i = days.findIndex((g) => g.date === current);
    const next = days[Math.max(0, Math.min(days.length - 1, i + d))];
    if (next) onDate(next.date);
  };

  if (clips == null) {
    return (
      <div className="day-page">
        <section className="day-page__main" role="status" aria-label="Loading">
          <div className="day-page__loading skeleton" />
        </section>
      </div>
    );
  }
  if (days.length === 0) {
    return (
      <div className="empty-state">
        <p className="empty-state__title">No days yet</p>
        <p className="empty-state__hint">Each day you shoot shows up here once it is imported.</p>
      </div>
    );
  }

  return (
    <div className="day-page">
      <nav
        className="day-page__list"
        tabIndex={0}
        aria-label="Days"
        onKeyDown={(e) => {
          if (e.key === "ArrowDown" || e.key === "ArrowRight") move(1);
          else if (e.key === "ArrowUp" || e.key === "ArrowLeft") move(-1);
          else return;
          e.preventDefault();
        }}
      >
        {days.map((g) => (
          <button
            key={g.date}
            className="day-page__day"
            aria-current={g.date === current ? "date" : undefined}
            onClick={() => onDate(g.date)}
          >
            <span className="day-page__day-date">{fmtDateShort(g.date)}</span>
            <span className="day-page__day-count">
              {g.clips.length} clip{g.clips.length === 1 ? "" : "s"} ·{" "}
              {fmtDuration(g.clips.reduce((s, c) => s + (c.durationS ?? 0), 0))}
            </span>
          </button>
        ))}
      </nav>
      <section className="day-page__main">
        {current && <h2 className="day-page__title">{fmtDate(current)}</h2>}
        {error && (
          <p className="alert" role="alert">
            {error}
          </p>
        )}
        {view && view.date === current ? (
          <DayTimeline day={view} onOpen={(c, t) => onOpen(c, t, view.clips)} />
        ) : (
          !error && (
            <div className="day-page__loading skeleton" role="status" aria-label="Loading" />
          )
        )}
      </section>
    </div>
  );
}
