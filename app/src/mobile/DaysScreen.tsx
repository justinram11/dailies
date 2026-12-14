// Days (P12-T5): newest first, each with its cover, clip count and summary. Search on top,
// pull to refresh.
import { useRef, useState, type FormEvent } from "react";
import { fmtDateShort, fmtDuration, plural } from "../format";
import { Sprite } from "../library/Sprite";
import { spriteUrl } from "./api";
import { usePhone } from "./context";
import { useLoad, usePullToRefresh, useScrollMemory } from "./hooks";
import { go } from "./router";
import { Icon, Problem, Spinner, TopBar } from "./ui";

export function DaysScreen() {
  const { backend } = usePhone();
  const days = useLoad(() => backend.days(), [backend]);
  const scroller = useRef<HTMLDivElement>(null);
  const pull = usePullToRefresh(scroller, days.reload);
  const [q, setQ] = useState("");
  useScrollMemory(scroller, "days", !!days.data);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    const t = q.trim();
    if (t) go({ name: "search", q: t });
  };

  return (
    <div className="m-screen">
      <TopBar
        title="Dailies"
        right={
          <button
            className="m-icon-btn"
            onClick={() => go({ name: "exports" })}
            aria-label="Exports"
          >
            <Icon name="exports" />
          </button>
        }
      />
      <div className="m-scroll" ref={scroller}>
        <div className="m-pull" style={{ height: `${pull * 48}px`, opacity: pull }}>
          <Icon name="refresh" />
        </div>
        <form className="m-search" onSubmit={submit} role="search">
          <Icon name="search" />
          <input
            type="search"
            enterKeyHint="search"
            placeholder="Search what was said or seen"
            value={q}
            onChange={(e) => setQ(e.target.value)}
            aria-label="Search"
          />
        </form>
        {days.error != null && !days.data && (
          <Problem error={days.error} onRetry={() => void days.reload()} />
        )}
        {!days.data && days.loading && <Spinner />}
        {days.data?.length === 0 && (
          <p className="m-empty">No footage yet. Import a card on the PC first.</p>
        )}
        <ul className="m-days">
          {days.data?.map((d) => (
            <li key={d.date}>
              <button className="m-day" onClick={() => go({ name: "day", date: d.date })}>
                <div className="m-day__poster">
                  <Sprite
                    url={d.cover ? spriteUrl(backend, d.cover) : null}
                    thumbs={d.cover?.thumbs ?? null}
                  />
                </div>
                <div className="m-day__text">
                  <span className="m-day__date">{fmtDateShort(d.date)}</span>
                  <span className="m-day__meta">
                    {plural(d.clips, "clip")} · {fmtDuration(d.durationS)}
                  </span>
                  {d.summary && <span className="m-day__summary">{d.summary}</span>}
                </div>
              </button>
            </li>
          ))}
        </ul>
        {days.error != null && days.data && (
          <p className="m-note">Couldn't refresh. Showing what was loaded before.</p>
        )}
      </div>
    </div>
  );
}
