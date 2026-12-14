// The day's story (P5-T5, M4): its events (when, title, summary) and highlights (notable
// scenes with the frame at that moment; a click opens the viewer there). See
// phase-3-ui-notes.md "M4 UI".
import type { DayView, LibraryClip } from "../api";
import { fmtTimeOfDay } from "../format";
import { Sprite } from "../library/Sprite";
import { useMedia } from "../media";
import { tileAt } from "../search/searchLogic";
import "./DayStory.css";

interface Props {
  day: DayView;
  onOpen: (clip: LibraryClip, t?: number) => void;
}

export function DayStory({ day, onOpen }: Props) {
  const { spriteFor } = useMedia();
  if (day.events.length === 0 && day.highlights.length === 0) return null;
  const tz = day.clips[0]?.tzOffsetMin ?? null;
  const clipsIn = (t0: number, t1: number) =>
    day.clips.filter((c) => c.startUtc != null && c.startUtc >= t0 && c.startUtc <= t1).length;
  return (
    <section className="day-story" aria-label="Events and highlights">
      {day.events.length > 0 && (
        <div className="day-story__group">
          <h3 className="day-story__label">Events</h3>
          <ol className="day-story__events">
            {day.events.map((e) => {
              const n = clipsIn(e.tStartUtc, e.tEndUtc);
              return (
                <li key={e.id} className="day-story__event">
                  <div className="day-story__when">
                    <span className="day-story__time">
                      {fmtTimeOfDay(e.tStartUtc, tz)}–{fmtTimeOfDay(e.tEndUtc, tz)}
                    </span>
                    {n > 0 && (
                      <span className="day-story__count">
                        {n} clip{n === 1 ? "" : "s"}
                      </span>
                    )}
                  </div>
                  <div className="day-story__what">
                    <h4 className="day-story__title">{e.title ?? "Untitled event"}</h4>
                    {e.summary && <p className="day-story__summary">{e.summary}</p>}
                  </div>
                </li>
              );
            })}
          </ol>
        </div>
      )}
      {day.highlights.length > 0 && (
        <div className="day-story__group">
          <h3 className="day-story__label">Highlights</h3>
          <ul className="day-story__highlights">
            {day.highlights.map((h) => {
              const clip = day.clips.find((c) => c.id === h.clipId);
              if (!clip) return null;
              const at =
                clip.startUtc != null
                  ? fmtTimeOfDay(clip.startUtc + h.t0 * 1000, clip.tzOffsetMin)
                  : null;
              return (
                <li key={`${h.clipId}@${h.t0}`}>
                  <button
                    className="day-story__highlight"
                    onClick={() => onOpen(clip, h.t0)}
                    title={h.caption ?? undefined}
                    aria-label={`Open the highlight${at ? ` at ${at}` : ""}: ${h.caption ?? clip.originalName}`}
                  >
                    <span className="day-story__thumb">
                      <Sprite
                        url={spriteFor(clip) ?? null}
                        thumbs={clip.thumbs}
                        index={clip.thumbs ? tileAt(clip.thumbs, (h.t0 + h.t1) / 2) : undefined}
                      />
                      {at && <span className="badge day-story__at tabular">{at}</span>}
                    </span>
                    <span
                      className={`day-story__caption${h.caption ? "" : " day-story__caption--none"}`}
                    >
                      {h.caption ?? "Not captioned yet"}
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </section>
  );
}
