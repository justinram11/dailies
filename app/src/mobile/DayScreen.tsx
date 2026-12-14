// One day (P12-T5): the clips as a grid of posters, under event headings when the day has
// events. Tap a clip to play it.
import { useMemo, useRef } from "react";
import { fmtDate, fmtDuration, fmtTimeOfDay, plural } from "../format";
import { Sprite } from "../library/Sprite";
import { spriteUrl } from "./api";
import { usePhone } from "./context";
import { dayCache } from "./dayCache";
import { groupByEvent } from "./logic";
import { useLoad, usePullToRefresh, useScrollMemory } from "./hooks";
import { back, go } from "./router";
import { ProfileDot, Problem, Spinner, TopBar } from "./ui";

export function DayScreen({ date }: { date: string }) {
  const { backend } = usePhone();
  const day = useLoad(async () => {
    const d = await backend.day(date);
    dayCache.set(date, d);
    return d;
  }, [backend, date]);
  const scroller = useRef<HTMLDivElement>(null);
  const pull = usePullToRefresh(scroller, day.reload);
  useScrollMemory(scroller, `day:${date}`, !!day.data);
  const groups = useMemo(() => (day.data ? groupByEvent(day.data) : []), [day.data]);
  const total = day.data?.clips.reduce((s, c) => s + (c.durationS ?? 0), 0) ?? 0;

  return (
    <div className="m-screen">
      <TopBar
        title={fmtDate(date)}
        subtitle={
          day.data ? `${plural(day.data.clips.length, "clip")} · ${fmtDuration(total)}` : null
        }
        onBack={() => back({ name: "days" })}
      />
      <div className="m-scroll" ref={scroller}>
        <div className="m-pull" style={{ height: `${pull * 48}px`, opacity: pull }} />
        {day.error != null && !day.data && (
          <Problem error={day.error} onRetry={() => void day.reload()} />
        )}
        {!day.data && day.loading && <Spinner />}
        {day.data?.summary && <p className="m-day-summary">{day.data.summary}</p>}
        {groups.map((g) => (
          <section key={g.key} className="m-group">
            {g.title && <h2 className="m-group__title">{g.title}</h2>}
            <ul className="m-grid">
              {g.clips.map((c) => (
                <li key={c.id}>
                  <button
                    className="m-tile"
                    onClick={() => go({ name: "clip", id: c.id, t: null })}
                    aria-label={`Clip at ${fmtTimeOfDay(c.startUtc, c.tzOffsetMin)}, ${fmtDuration(c.durationS)}`}
                  >
                    <Sprite url={spriteUrl(backend, c)} thumbs={c.thumbs} />
                    <span className="m-tile__chip m-tile__chip--left">
                      <ProfileDot profile={c.colorProfile} />
                      {fmtTimeOfDay(c.startUtc, c.tzOffsetMin)}
                    </span>
                    <span className="m-tile__chip m-tile__chip--right">
                      {fmtDuration(c.durationS)}
                    </span>
                    {c.playable === "none" && (
                      <span className="m-tile__badge">Not ready to play</span>
                    )}
                  </button>
                </li>
              ))}
            </ul>
          </section>
        ))}
      </div>
    </div>
  );
}
